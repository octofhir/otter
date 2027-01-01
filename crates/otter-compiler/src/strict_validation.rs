//! Early errors the parser does not raise.
//!
//! Rejects the ECMA-262 strict-mode and block-level lexical early errors that
//! `oxc_parser` does not flag on its own, before the bytecode lowering
//! pipeline, so they surface as a `SyntaxError` with phase `parse`.
//!
//! # Contents
//! - [EarlyErrors] checks syntax as [crate::capture] visits each node.
//! - Capture records declarations and reports their conflicts here.
//! - [ControlValidator] checks label boundaries and static-block restrictions.
//! - The same walk checks `super` and `new.target` at their lexical owner.
//! - The active lexical binding also owns the class `arguments` restriction.
//!
//! # Invariants
//! - Strictness is tracked as a stack: source-level strict (force,
//!   module mode, or top-level `"use strict"`), function-level strict
//!   (inherited from outer or own-body directive), and class bodies
//!   (unconditionally strict per ECMA-262 §10.2.10).
//! - Each `enter_*` hook runs before its node's children are walked and each
//!   `leave_*` after; a hook that brackets part of a node (a method value, a
//!   field initializer, a class body) runs around exactly that part.
//! - The passes emit owned [`SyntaxDiagnostic`] entries; no `oxc`
//!   handles cross the crate boundary.
//!
//! # See also
//! - ECMA-262 §12.9.3.1 Static Semantics: Early Errors for
//!   NumericLiteral (LegacyOctalIntegerLiteral and
//!   NonOctalDecimalIntegerLiteral are early errors in strict code):
//!   <https://tc39.es/ecma262/#sec-literals-numeric-literals-static-semantics-early-errors>
//! - ECMA-262 §10.2.10 ClassBody is always strict mode code:
//!   <https://tc39.es/ecma262/#sec-strict-mode-code>

use std::collections::BTreeMap;

use otter_syntax::{SourceGoal, SyntaxDiagnostic};
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingIdentifier, BindingPattern, Class, ClassElement,
    DoWhileStatement, Expression, ForInStatement, ForOfStatement, ForStatement, ForStatementLeft,
    Function, IdentifierReference, IfStatement, LabeledStatement, MethodDefinitionKind,
    NumericLiteral, PropertyKey, Statement, StringLiteral, Super, UnaryExpression, UnaryOperator,
    VariableDeclarationKind, WhileStatement,
};
use oxc_span::Span;

use crate::CompileError;

/// Syntax and scope diagnostics of a single capture walk.
pub(crate) struct EarlyErrors {
    pub(crate) strict: StrictValidator,
    pub(crate) blocks: ControlValidator,
}

impl EarlyErrors {
    pub(crate) fn new(
        directives: &[oxc_ast::ast::Directive<'_>],
        context: EarlyErrorContext,
    ) -> Self {
        let source_strict = context.source_strict;
        let mut strict = StrictValidator {
            strict_stack: vec![context.source_strict],
            bindings: vec![ThisBinding {
                arguments_restriction: context
                    .in_class_initializer
                    .then_some(ArgumentsRestriction::Field),
                super_property: context.super_property_allowed,
                super_call: context.super_call_allowed,
                new_target_restriction: context.new_target_restriction,
            }],
            super_call_callee: None,
            private_names: context.private_names.map(|names| vec![names]),
            class_is_derived: Vec::new(),
            diagnostics: Vec::new(),
        };
        strict.check_directive_prologue(directives, source_strict);
        Self {
            strict,
            blocks: ControlValidator::default(),
        }
    }

    pub(crate) fn is_strict(&self) -> bool {
        self.strict.is_strict()
    }

    pub(crate) fn declaration_error(
        &mut self,
        code: &str,
        name: &str,
        reason: &str,
        span: Option<Span>,
    ) {
        self.blocks.diagnostics.push(SyntaxDiagnostic {
            code: code.to_owned(),
            message: format!("SyntaxError: `{name}` {reason}"),
            range: span.map(|span| (span.start, span.end)),
            help: None,
        });
    }

    /// The strict-mode early errors (§12.9.3.1, §15.7 and the rest that
    /// `oxc_parser` does not flag), one diagnostic per violation in order of
    /// appearance.
    pub(crate) fn strict_result(&mut self) -> Result<(), CompileError> {
        diagnostics_result(std::mem::take(&mut self.strict.diagnostics))
    }

    /// The block-level lexical early errors (§14.2.1, §14.12.1): duplicate
    /// lexical names and lexical/var conflicts of every statement list.
    pub(crate) fn block_result(&mut self) -> Result<(), CompileError> {
        diagnostics_result(std::mem::take(&mut self.blocks.diagnostics))
    }
}

fn diagnostics_result(diagnostics: Vec<SyntaxDiagnostic>) -> Result<(), CompileError> {
    if diagnostics.is_empty() {
        return Ok(());
    }
    let messages = diagnostics.iter().map(|d| d.message.clone()).collect();
    Err(CompileError::Syntax {
        messages,
        diagnostics,
    })
}

/// What the code around a validated body allows.
#[derive(Debug, Clone, Default)]
pub struct EarlyErrorContext {
    /// The body is strict from its first token.
    pub source_strict: bool,
    /// The top-level grammar that rejects new.target, if any.
    pub new_target_restriction: Option<SourceGoal>,
    /// `super.x` is valid at the top level (a direct eval in a method).
    pub super_property_allowed: bool,
    /// `super()` is valid at the top level (a direct eval in a derived
    /// constructor).
    pub super_call_allowed: bool,
    /// Direct eval inherits the initializer's ban on free arguments references.
    pub in_class_initializer: bool,
    /// Private names of the enclosing classes; `None` skips the
    /// AllPrivateNamesValid check.
    pub private_names: Option<crate::HashSet<String>>,
}

// Arrows inherit the current binding. Ordinary functions, field initializers
// and static blocks introduce their own. Computed keys use the outer binding.
#[derive(Default)]
struct ThisBinding {
    arguments_restriction: Option<ArgumentsRestriction>,
    super_property: bool,
    super_call: bool,
    new_target_restriction: Option<SourceGoal>,
}

enum ArgumentsRestriction {
    Field,
    StaticBlock,
}

pub(crate) struct StrictValidator {
    strict_stack: Vec<bool>,
    bindings: Vec<ThisBinding>,
    /// Start of the `super` that is the callee of the `super(...)` call
    /// being walked: the call's own target, not a SuperProperty.
    super_call_callee: Option<u32>,
    /// Private names each enclosing class declares, outermost first; `None`
    /// when the code's private environment is not known here.
    private_names: Option<Vec<crate::HashSet<String>>>,
    /// Whether each enclosing class has a heritage, innermost last.
    class_is_derived: Vec<bool>,
    diagnostics: Vec<SyntaxDiagnostic>,
}

impl StrictValidator {
    fn is_strict(&self) -> bool {
        self.strict_stack.last().copied().unwrap_or(false)
    }

    /// §12.9.4.1 — a Directive Prologue whose code is strict (an
    /// inherited strictness or its own `"use strict"`) may not contain
    /// a StringLiteral with a LegacyOctalEscapeSequence or a
    /// NonOctalDecimalEscapeSequence. The `"use strict"` directive
    /// makes the WHOLE prologue strict, including the literals ahead
    /// of it, which is the case the parser cannot decide on its own.
    fn check_directive_prologue(
        &mut self,
        directives: &[oxc_ast::ast::Directive<'_>],
        outer_strict: bool,
    ) {
        let prologue_strict = outer_strict
            || directives
                .iter()
                .any(|d| d.directive.as_str() == "use strict");
        if !prologue_strict {
            return;
        }
        for directive in directives {
            let Some(span) = legacy_escape_span(directive.directive.as_str(), directive.span)
            else {
                continue;
            };
            self.diagnostics.push(SyntaxDiagnostic {
                code: "STRICT_DIRECTIVE_LEGACY_ESCAPE".to_string(),
                message: "SyntaxError: octal escape sequences are not allowed in strict mode (§12.9.4.1)"
                    .to_string(),
                range: Some((span.start, span.end)),
                help: Some(
                    "write the character with an \\x or \\u escape, or drop the use-strict directive"
                        .to_string(),
                ),
            });
        }
    }

    /// §15.7.1 AllPrivateNamesValid — `#name` must be declared by an
    /// enclosing class.
    fn check_private_name(&mut self, name: &str, span: Span) {
        let Some(stack) = &self.private_names else {
            return;
        };
        if stack.iter().any(|names| names.contains(name)) {
            return;
        }
        self.diagnostics.push(SyntaxDiagnostic {
            code: "UNDECLARED_PRIVATE_NAME".to_string(),
            message: format!(
                "SyntaxError: private name `#{name}` is not declared by an enclosing class (§15.7.1)"
            ),
            range: Some((span.start, span.end)),
            help: None,
        });
    }

    fn super_allowed(&self) -> bool {
        self.bindings
            .last()
            .is_some_and(|scope| scope.super_property)
    }

    /// Walk a class body and flag duplicate `PrivateBoundNames` per
    /// ECMA-262 §15.7.1.
    ///
    /// Allowed shapes for the same name within one class:
    ///   - exactly one getter + one setter with matching staticness
    ///     (instance accessor pair OR static accessor pair).
    ///
    /// Anything else — two methods, method + field, two fields,
    /// async generator + field, static + instance with the same name,
    /// getter without setter twice, etc. — is a Syntax Error.
    fn check_private_bound_names(&mut self, class: &Class<'_>) {
        // Bucket entries by private name. Each entry records its kind
        // (the spec-relevant role) and staticness so the getter/setter
        // exception can match precisely.
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum PrivKind {
            Method,
            Get,
            Set,
            Field,
        }
        let mut buckets: BTreeMap<&str, Vec<(PrivKind, bool, oxc_span::Span)>> = BTreeMap::new();
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(m) => {
                    if let PropertyKey::PrivateIdentifier(id) = &m.key {
                        let kind = match m.kind {
                            MethodDefinitionKind::Get => PrivKind::Get,
                            MethodDefinitionKind::Set => PrivKind::Set,
                            MethodDefinitionKind::Method => PrivKind::Method,
                            MethodDefinitionKind::Constructor => PrivKind::Method,
                        };
                        buckets
                            .entry(id.name.as_str())
                            .or_default()
                            .push((kind, m.r#static, id.span));
                    }
                }
                ClassElement::PropertyDefinition(p) => {
                    if let PropertyKey::PrivateIdentifier(id) = &p.key {
                        buckets.entry(id.name.as_str()).or_default().push((
                            PrivKind::Field,
                            p.r#static,
                            id.span,
                        ));
                    }
                }
                ClassElement::AccessorProperty(a) => {
                    if let PropertyKey::PrivateIdentifier(id) = &a.key {
                        buckets.entry(id.name.as_str()).or_default().push((
                            PrivKind::Field,
                            a.r#static,
                            id.span,
                        ));
                    }
                }
                _ => {}
            }
        }
        for (name, entries) in &buckets {
            if entries.len() < 2 {
                continue;
            }
            // §15.7.1 exception: exactly one getter and one setter
            // sharing staticness. Anything else is a SyntaxError.
            let allowed = entries.len() == 2 && {
                let (k0, s0, _) = entries[0];
                let (k1, s1, _) = entries[1];
                s0 == s1
                    && ((k0 == PrivKind::Get && k1 == PrivKind::Set)
                        || (k0 == PrivKind::Set && k1 == PrivKind::Get))
            };
            if allowed {
                continue;
            }
            // Flag every entry past the first so each duplicate gets
            // a diagnostic anchored at its own site.
            for (_, _, span) in entries.iter().skip(1) {
                self.diagnostics.push(SyntaxDiagnostic {
                    code: "CLASS_DUPLICATE_PRIVATE_NAME".to_string(),
                    message: format!(
                        "SyntaxError: duplicate private name `{name}` in class body (§15.7.1; \
                         the only allowed dup is one getter + one setter pair with matching \
                         static-ness)"
                    ),
                    range: Some((span.start, span.end)),
                    help: Some(
                        "rename one of the private members, or merge them into a single \
                         getter/setter pair"
                            .to_string(),
                    ),
                });
            }
        }
        if let Some(stack) = &mut self.private_names {
            stack.push(buckets.into_keys().map(str::to_owned).collect());
        }
    }

    /// Flag a function with a `"use strict"` directive in its body
    /// AND a non-simple parameter list. ECMA-262 §15.2.1, §15.3.1,
    /// §15.4.1, §15.6.1 reject the combination because the strict
    /// directive cannot apply to the parameter-initialization step
    /// (which may already have started running expressions through
    /// default values, destructuring binds, etc.).
    fn flag_non_simple_use_strict(&mut self, span: oxc_span::Span) {
        self.diagnostics.push(SyntaxDiagnostic {
            code: "STRICT_DIRECTIVE_WITH_NON_SIMPLE_PARAMS".to_string(),
            message: "SyntaxError: `\"use strict\"` directive cannot appear in a function with a \
                 non-simple parameter list (rest, default, or destructuring) \
                 (§15.2.1 / §15.3.1 / §15.4.1 / §15.6.1)"
                .to_string(),
            range: Some((span.start, span.end)),
            help: Some(
                "remove the `\"use strict\"` directive — the function inherits strictness from \
                 the enclosing scope; or rewrite the parameter list as plain identifiers"
                    .to_string(),
            ),
        });
    }

    /// Flag a `for-in` / `for-of` head whose ForBinding declarator
    /// carries an Initializer.
    ///
    /// - `for-in`: ECMA-262 §13.7.5.1 forbids the Initializer for
    ///   `let` / `const` / `using` / destructuring bindings
    ///   unconditionally, and Annex B §B.3.5 grants `var x = init`
    ///   only in sloppy mode. Strict-mode `var` with an Initializer
    ///   is also a SyntaxError.
    /// - `for-of`: Initializer is never legal regardless of mode.
    ///
    /// `kind_label` is `"for-in"` or `"for-of"`; the helper picks
    /// the right relaxation through the `is_for_of` flag derived
    /// from the label.
    fn flag_for_head_initializer(&mut self, left: &ForStatementLeft<'_>, kind_label: &'static str) {
        let ForStatementLeft::VariableDeclaration(decl) = left else {
            return;
        };
        let is_for_of = kind_label == "for-of";
        let allow_var_init_in_sloppy =
            !self.is_strict() && matches!(decl.kind, VariableDeclarationKind::Var) && !is_for_of;
        for declarator in &decl.declarations {
            let Some(init) = &declarator.init else {
                continue;
            };
            // Destructuring patterns (object / array) never tolerate
            // an Initializer in for-in / for-of heads, even in
            // sloppy mode (Annex B §B.3.5 only relaxes simple `var`).
            let destructuring = !matches!(declarator.id, BindingPattern::BindingIdentifier(_));
            if allow_var_init_in_sloppy && !destructuring {
                continue;
            }
            let init_span = oxc_span::GetSpan::span(init);
            self.diagnostics.push(SyntaxDiagnostic {
                code: "FOR_HEAD_INITIALIZER".to_string(),
                message: format!(
                    "SyntaxError: `{kind_label}` head declarator cannot carry an initializer \
                     (§13.7.5.1; Annex B §B.3.5 grants only sloppy `for (var x = ... in ...)`, \
                     which never extends to `for-of` or destructuring patterns)"
                ),
                range: Some((init_span.start, init_span.end)),
                help: Some(
                    "drop the `= …` initializer from the `for` head; assign the value inside \
                     the loop body instead"
                        .to_string(),
                ),
            });
        }
    }

    /// Flag a `FunctionDeclaration` appearing as the direct body of
    /// a control-flow statement (if / while / for / labeled / etc.).
    ///
    /// ECMA-262 §13.6.1.1 / §13.7.2.1 / §13.7.3.1 / §13.7.4.1 /
    /// §13.7.5.1 / §14.13.1: it is a Syntax Error if
    /// `IsLabelledFunction(Statement)` is true. Annex B §B.3.2
    /// relaxes only the `IfStatement` arm and only for sloppy mode;
    /// strict mode rejects unconditionally for every controller.
    /// `context_label` is folded into the diagnostic so the engine
    /// reports which controller hosted the offender.
    fn flag_function_declaration_body(&mut self, body: &Statement<'_>, context_label: &str) {
        if !self.is_strict() {
            return;
        }
        let Some(span) = function_declaration_body_span(body) else {
            return;
        };
        self.diagnostics.push(SyntaxDiagnostic {
            code: "STRICT_FUNCTION_AS_STATEMENT_BODY".to_string(),
            message: format!(
                "SyntaxError: function declarations cannot appear as the direct body of \
                 `{context_label}` in strict mode (§13.6.1.1 / §13.7.x.1 \
                 IsLabelledFunction early error)"
            ),
            range: Some((span.start, span.end)),
            help: Some(
                "wrap the function declaration in a block `{ … }` or convert it to a function \
                 expression assigned to a binding"
                    .to_string(),
            ),
        });
    }

    /// §13.6.1 IfStatement Static Semantics: Early Errors — it is a
    /// Syntax Error if `IsLabelledFunction(Statement)` is true for
    /// either branch, in *both* modes. Annex B §B.3.2 relaxes only a
    /// bare `FunctionDeclaration` branch in sloppy code; a labelled
    /// one (`if (x) L: function f(){}`) is always rejected. The bare
    /// strict-mode case is handled by `flag_function_declaration_body`.
    fn flag_labelled_function_branch(&mut self, body: &Statement<'_>, context_label: &str) {
        if !matches!(body, Statement::LabeledStatement(_)) {
            return;
        }
        let Some(span) = labelled_function_body_span(body) else {
            return;
        };
        self.diagnostics.push(SyntaxDiagnostic {
            code: "LABELLED_FUNCTION_AS_STATEMENT_BODY".to_string(),
            message: format!(
                "SyntaxError: a labelled function declaration cannot be the body of \
                 `{context_label}` (§13.6.1 IsLabelledFunction early error)"
            ),
            range: Some((span.start, span.end)),
            help: Some("wrap the labelled function declaration in a block `{ … }`".to_string()),
        });
    }

    fn flag_iteration_function_body(&mut self, body: &Statement<'_>, context_label: &str) {
        let Some(span) = labelled_function_body_span(body) else {
            return;
        };
        self.diagnostics.push(SyntaxDiagnostic {
            code: "ITERATION_FUNCTION_AS_STATEMENT_BODY".to_string(),
            message: format!(
                "SyntaxError: a function declaration cannot be the body of `{context_label}` \
                 (§13.7.x.1 IsLabelledFunction early error)"
            ),
            range: Some((span.start, span.end)),
            help: Some("wrap the function declaration in a block `{ … }`".to_string()),
        });
    }
}

/// `Some(span)` when the raw text of a string literal contains a
/// LegacyOctalEscapeSequence (`\1` … `\7`, `\0` followed by a decimal
/// digit) or a NonOctalDecimalEscapeSequence (`\8`, `\9`).
fn legacy_escape_span(raw: &str, span: Span) -> Option<Span> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let Some(&next) = bytes.get(i + 1) else {
            break;
        };
        match next {
            b'1'..=b'9' => return Some(span),
            b'0' if matches!(bytes.get(i + 2), Some(b'0'..=b'9')) => return Some(span),
            _ => {}
        }
        i += 2;
    }
    None
}

impl StrictValidator {
    pub(crate) fn enter_new_target(&mut self, it: &oxc_ast::ast::NewTarget) {
        let Some(goal) = self
            .bindings
            .last()
            .and_then(|scope| scope.new_target_restriction)
        else {
            return;
        };
        let (code, message) = match goal {
            SourceGoal::Script => (
                "SCRIPT_NEW_TARGET",
                "SyntaxError: `new.target` is not valid in this script context (§16.1.1)",
            ),
            SourceGoal::Module => (
                "MODULE_NEW_TARGET",
                "SyntaxError: `new.target` is not valid directly in module code (§16.2.1)",
            ),
        };
        self.diagnostics.push(SyntaxDiagnostic {
            code: code.to_string(),
            message: message.to_string(),
            range: Some((it.span.start, it.span.end)),
            help: Some("use `new.target` inside a function or class constructor".to_string()),
        });
    }
}

/// Return the source span of a `FunctionDeclaration` when `body` is
/// that exact AST shape (rather than e.g. a `BlockStatement` or a
/// `LabeledStatement` that wraps one). Used by the strict-mode body
/// check so the diagnostic points at the offending function header.
fn function_declaration_body_span(body: &Statement<'_>) -> Option<Span> {
    match body {
        Statement::FunctionDeclaration(func) => Some(func.span),
        _ => None,
    }
}

/// §8.5.2 IsLabelledFunction — return the offending function span when
/// `body` is a `FunctionDeclaration` reached through zero or more
/// `LabeledStatement` wrappers (`L: M: function f(){}`). Used by the
/// iteration-statement controllers, where a labelled function body is a
/// Syntax Error in *both* strict and sloppy modes (Annex B relaxes only
/// the `IfStatement` arm).
fn labelled_function_body_span(body: &Statement<'_>) -> Option<Span> {
    match body {
        Statement::FunctionDeclaration(func) => Some(func.span),
        Statement::LabeledStatement(labelled) => labelled_function_body_span(&labelled.body),
        _ => None,
    }
}

/// Node hooks of the pass, driven by the unit's one analysis walk
/// (`crate::capture`): each `enter_*` runs before the node's children are
/// walked and each `leave_*` after.
impl StrictValidator {
    pub(crate) fn enter_object_expression<'a>(&mut self, it: &oxc_ast::ast::ObjectExpression<'a>) {
        // §13.2.5.1 — an object literal (not an assignment pattern) may
        // name at most one `__proto__: value` PropertyDefinition; shorthand,
        // method and computed forms are ordinary properties.
        let mut seen_proto = false;
        for property in &it.properties {
            let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = property else {
                continue;
            };
            let is_proto_key = !p.computed
                && match &p.key {
                    oxc_ast::ast::PropertyKey::StaticIdentifier(id) => id.name == "__proto__",
                    oxc_ast::ast::PropertyKey::StringLiteral(literal) => {
                        literal.value == "__proto__"
                    }
                    _ => false,
                };
            if is_proto_key
                && !p.shorthand
                && !p.method
                && matches!(p.kind, oxc_ast::ast::PropertyKind::Init)
                && std::mem::replace(&mut seen_proto, true)
            {
                self.diagnostics.push(SyntaxDiagnostic {
                    code: "DUPLICATE_PROTO".to_string(),
                    message: "SyntaxError: duplicate __proto__ property in object literal"
                        .to_string(),
                    range: Some((p.span.start, p.span.end)),
                    help: None,
                });
            }
        }
    }

    pub(crate) fn parameter_await(&mut self, span: Span, arrow: bool) {
        self.diagnostics.push(SyntaxDiagnostic {
            code: if arrow {
                "ARROW_PARAMS_CONTAIN_AWAIT"
            } else {
                "ASYNC_FUNCTION_PARAMS_CONTAIN_AWAIT"
            }
            .into(),
            message: "SyntaxError: parameter initializers cannot contain an AwaitExpression".into(),
            range: Some((span.start, span.end)),
            help: Some("move `await` out of the parameter list".into()),
        });
    }

    pub(crate) fn parameter_yield(&mut self, span: Span, arrow: bool) {
        self.diagnostics.push(SyntaxDiagnostic {
            code: if arrow {
                "ARROW_PARAMS_CONTAIN_YIELD"
            } else {
                "GENERATOR_FUNCTION_PARAMS_CONTAIN_YIELD"
            }
            .into(),
            message: "SyntaxError: parameter initializers cannot contain a YieldExpression".into(),
            range: Some((span.start, span.end)),
            help: Some("move `yield` out of the parameter list".into()),
        });
    }

    pub(crate) fn enter_function<'a>(
        &mut self,
        it: &Function<'a>,
        method: Option<MethodDefinitionKind>,
        formals: &crate::Formals,
    ) {
        let body_strict = formals.body_strict;
        // §15.2.1 FunctionDeclaration / §15.3.1 FunctionExpression
        // Static Semantics: Early Errors — a `"use strict"` directive
        // is forbidden inside a function whose FormalParameterList is
        // non-simple (rest parameter, default initializer, or
        // destructuring pattern). The directive itself would be a
        // SyntaxError so we flag at the function span.
        if body_strict && !formals.simple {
            self.flag_non_simple_use_strict(it.span);
        }
        let inner_strict = self.is_strict() || body_strict;
        if let Some(body) = it.body.as_deref() {
            let outer_strict = self.is_strict();
            self.check_directive_prologue(&body.directives, outer_strict);
        }
        self.strict_stack.push(inner_strict);
        self.bindings.push(ThisBinding {
            super_property: method.is_some(),
            super_call: method == Some(MethodDefinitionKind::Constructor)
                && self.class_is_derived.last() == Some(&true),
            ..Default::default()
        });
    }

    pub(crate) fn leave_function<'a>(&mut self, _it: &Function<'a>) {
        self.bindings.pop();
        self.strict_stack.pop();
    }

    pub(crate) fn enter_arrow_function_expression<'a>(
        &mut self,
        it: &ArrowFunctionExpression<'a>,
        formals: &crate::Formals,
    ) {
        let body_strict = formals.body_strict;
        // §15.4.1 ArrowFunction / §15.6.1 AsyncArrowFunction Static
        // Semantics: Early Errors — same `"use strict"` /
        // non-simple-params restriction applies.
        if body_strict && !formals.simple {
            self.flag_non_simple_use_strict(it.span);
        }
        let inner_strict = self.is_strict() || body_strict;
        self.strict_stack.push(inner_strict);
    }

    pub(crate) fn leave_arrow_function_expression<'a>(
        &mut self,
        _it: &ArrowFunctionExpression<'a>,
    ) {
        self.strict_stack.pop();
    }

    pub(crate) fn enter_private_field_expression<'a>(
        &mut self,
        it: &oxc_ast::ast::PrivateFieldExpression<'a>,
    ) {
        self.check_private_name(it.field.name.as_str(), it.field.span);
    }

    pub(crate) fn enter_private_in_expression<'a>(
        &mut self,
        it: &oxc_ast::ast::PrivateInExpression<'a>,
    ) {
        self.check_private_name(it.left.name.as_str(), it.left.span);
    }

    pub(crate) fn enter_with_statement<'a>(&mut self, it: &oxc_ast::ast::WithStatement<'a>) {
        // §14.11.1 — `with` is an early error in strict code.
        if self.is_strict() {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "STRICT_MODE_WITH".to_string(),
                message: "SyntaxError: `with` statements are not allowed in strict mode (§14.13)"
                    .to_string(),
                range: Some((it.span.start, it.span.end)),
                help: None,
            });
        }
    }

    pub(crate) fn enter_static_block(&mut self) {
        self.bindings.push(ThisBinding {
            super_property: true,
            arguments_restriction: Some(ArgumentsRestriction::StaticBlock),
            ..Default::default()
        });
    }

    pub(crate) fn leave_static_block(&mut self) {
        self.bindings.pop();
    }

    pub(crate) fn enter_super(&mut self, it: &Super) {
        if self.super_call_callee == Some(it.span.start) {
            self.super_call_callee = None;
            return;
        }
        if !self.super_allowed() {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "SUPER_OUTSIDE_METHOD".to_string(),
                message:
                    "SyntaxError: `super` is only valid in methods and eval code within methods \
                     (§19.2.1.1 PerformEval / SuperProperty early error)"
                        .to_string(),
                range: Some((it.span.start, it.span.end)),
                help: Some(
                    "`super` needs a method home object; indirect eval and ordinary functions \
                     do not provide one"
                        .to_string(),
                ),
            });
        }
    }

    pub(crate) fn enter_numeric_literal<'a>(&mut self, it: &NumericLiteral<'a>) {
        if !self.is_strict() {
            return;
        }
        let Some(raw) = it.raw else {
            return;
        };
        if is_legacy_numeric_form(raw.as_str()) {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "STRICT_LEGACY_NUMERIC".to_string(),
                message: format!(
                    "SyntaxError: legacy octal or non-octal-decimal integer literal `{}` is not allowed in strict mode",
                    raw.as_str()
                ),
                range: Some((it.span.start, it.span.end)),
                help: Some(
                    "use the `0o` prefix for octal literals in strict mode code".to_string(),
                ),
            });
        }
    }

    pub(crate) fn enter_if_statement<'a>(&mut self, it: &IfStatement<'a>) {
        self.flag_function_declaration_body(&it.consequent, "if");
        self.flag_labelled_function_branch(&it.consequent, "if");
        if let Some(alt) = &it.alternate {
            self.flag_function_declaration_body(alt, "else");
            self.flag_labelled_function_branch(alt, "else");
        }
    }

    pub(crate) fn enter_while_statement<'a>(&mut self, it: &WhileStatement<'a>) {
        self.flag_iteration_function_body(&it.body, "while");
    }

    pub(crate) fn enter_do_while_statement<'a>(&mut self, it: &DoWhileStatement<'a>) {
        self.flag_iteration_function_body(&it.body, "do-while");
    }

    pub(crate) fn enter_for_statement<'a>(&mut self, it: &ForStatement<'a>) {
        self.flag_iteration_function_body(&it.body, "for");
    }

    pub(crate) fn enter_for_in_statement<'a>(&mut self, it: &ForInStatement<'a>) {
        self.flag_iteration_function_body(&it.body, "for-in");
        // §13.7.5.1 ForIn/OfHeadEvaluation early error: ForBinding
        // declarators in a `for-in` head must not carry an
        // Initializer. Annex B §B.3.5 relaxes this for `for (var x =
        // init in obj)` in sloppy mode only; let / const / using and
        // destructuring patterns are always rejected, and `var` with
        // an Initializer is rejected in strict code.
        self.flag_for_head_initializer(&it.left, "for-in");
    }

    pub(crate) fn enter_for_of_statement<'a>(&mut self, it: &ForOfStatement<'a>) {
        self.flag_iteration_function_body(&it.body, "for-of");
        // §13.7.5.1 — `for-of` heads never permit Initializer on
        // any variant of ForBinding, regardless of strict mode.
        self.flag_for_head_initializer(&it.left, "for-of");
    }

    pub(crate) fn enter_labeled_statement<'a>(&mut self, it: &LabeledStatement<'a>) {
        // §14.13.1 LabelledStatement Static Semantics: Early Errors —
        // IsLabelledFunction(Statement) must not be true. Even in
        // sloppy mode a labelled function declaration as the labelled
        // body is forbidden; in strict mode all FunctionDeclaration
        // bodies are too, so we flag uniformly.
        self.flag_function_declaration_body(&it.body, "labeled");
        // §13.1 — a LabelIdentifier follows the same strict-mode
        // reserved-word rules as any Identifier (`yield: 1;` is a
        // SyntaxError in strict code, including the `yield`
        // escaped spelling, which oxc has already decoded).
        if self.is_strict() {
            let name = it.label.name.as_str();
            if matches!(
                name,
                "yield"
                    | "implements"
                    | "interface"
                    | "let"
                    | "package"
                    | "private"
                    | "protected"
                    | "public"
                    | "static"
            ) {
                self.diagnostics.push(SyntaxDiagnostic {
                    code: "STRICT_RESERVED_LABEL".to_string(),
                    message: format!(
                        "SyntaxError: `{name}` is a reserved word in strict mode and \
                         cannot be used as a label (§13.1)"
                    ),
                    range: Some((it.label.span.start, it.label.span.end)),
                    help: Some("rename the label".to_string()),
                });
            }
        }
    }

    pub(crate) fn enter_identifier_reference<'a>(&mut self, it: &IdentifierReference<'a>) {
        if it.name.as_str() == "arguments"
            && let Some(restriction) = self
                .bindings
                .last_mut()
                .and_then(|scope| scope.arguments_restriction.take())
        {
            // §15.7.1 ContainsArguments reports the first reference per
            // initializer. Arrows inherit it and functions start fresh.
            let (code, owner) = match restriction {
                ArgumentsRestriction::StaticBlock => (
                    "CLASS_STATIC_BLOCK_CONTAINS_ARGUMENTS",
                    "static initialization block",
                ),
                ArgumentsRestriction::Field => {
                    ("CLASS_FIELD_CONTAINS_ARGUMENTS", "field initializer")
                }
            };
            self.diagnostics.push(SyntaxDiagnostic {
                code: code.to_owned(),
                message: format!("SyntaxError: class {owner} cannot reference `arguments` (§15.7.1 ContainsArguments early error)"),
                range: Some((it.span.start, it.span.end)),
                help: Some("Pass the values explicitly to a method.".to_owned()),
            });
        }
        // ECMA-262 §13.1 Identifiers Static Semantics: Early Errors —
        // in strict-mode code an `IdentifierReference` must not be one
        // of the strict-mode FutureReservedWords or `yield`. The
        // parser already rejects `yield` inside generator bodies as a
        // YieldExpression rather than an `IdentifierReference`, so any
        // surviving `IdentifierReference` named `yield` reaches this
        // pass and is a syntax error in strict code (e.g.
        // `[ x = yield ] = []` in a strict script).
        // <https://tc39.es/ecma262/#sec-identifiers-static-semantics-early-errors>
        if self.is_strict() {
            let name = it.name.as_str();
            if matches!(
                name,
                "yield"
                    | "implements"
                    | "interface"
                    | "let"
                    | "package"
                    | "private"
                    | "protected"
                    | "public"
                    | "static"
            ) {
                self.diagnostics.push(SyntaxDiagnostic {
                    code: "STRICT_RESERVED_IDENTIFIER_REFERENCE".to_string(),
                    message: format!(
                        "SyntaxError: `{name}` is a reserved word in strict mode and \
                         cannot appear as an IdentifierReference (§13.1)"
                    ),
                    range: Some((it.span.start, it.span.end)),
                    help: Some(
                        "rename the reference; strict-mode reserved words may not be \
                         used as identifier references"
                            .to_string(),
                    ),
                });
            }
        }
    }

    pub(crate) fn enter_binding_identifier<'a>(&mut self, it: &BindingIdentifier<'a>) {
        // ECMA-262 §13.1.1 Static Semantics: Early Errors for
        // BindingIdentifier — in strict mode code, the binding name
        // must not be `eval` or `arguments` (§10.2.1, the strict-mode
        // restriction repeated across §14.1.2, §14.7.4, §15.7.1,
        // §15.10.1, etc.). One hook covers `var eval`, `let
        // arguments`, `function eval() {}`, `class eval {}`, formal
        // parameter `function f(eval) {}`, catch parameter `try {}
        // catch (arguments) {}`, destructuring target names, etc.
        if !self.is_strict() {
            return;
        }
        let name = it.name.as_str();
        if is_reserved_strict_binding_name(name) {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "STRICT_RESERVED_BINDING".to_string(),
                message: format!(
                    "SyntaxError: cannot bind name `{name}` in strict mode code (§13.1.1 \
                     BindingIdentifier reserves `eval`, `arguments`, and the strict-mode \
                     FutureReservedWords `implements` / `interface` / `let` / `package` / \
                     `private` / `protected` / `public` / `static` / `yield`)"
                ),
                range: Some((it.span.start, it.span.end)),
                help: Some(
                    "rename the binding; these identifiers are reserved by the strict-mode \
                     grammar and cannot be declared as bindings"
                        .to_string(),
                ),
            });
        }
    }

    /// A target is visited once at its identifier, whether it is a bare
    /// assignment, an update, a loop head or an object shorthand.
    pub(crate) fn check_assignment_identifier(&mut self, id: &IdentifierReference<'_>) {
        let name = id.name.as_str();
        if self.is_strict() && matches!(name, "eval" | "arguments") {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "STRICT_RESERVED_ASSIGNMENT_TARGET".to_string(),
                message: format!(
                    "SyntaxError: `{name}` is not a valid assignment target in strict mode"
                ),
                range: Some((id.span.start, id.span.end)),
                help: Some(
                    "rename the target; `eval` and `arguments` cannot be assigned in strict code"
                        .to_string(),
                ),
            });
        }
    }

    pub(crate) fn enter_unary_expression<'a>(&mut self, it: &UnaryExpression<'a>) {
        if matches!(it.operator, UnaryOperator::Delete) {
            // §13.5.1.1: `delete <IdentifierReference>` in strict.
            if self.is_strict()
                && let Some(name) = unwrap_parens_identifier(&it.argument)
            {
                self.diagnostics.push(SyntaxDiagnostic {
                    code: "STRICT_DELETE_IDENTIFIER".to_string(),
                    message: format!(
                        "SyntaxError: `delete {name}` is not allowed in strict mode \
                         (UnaryExpression :: delete UnaryExpression resolves to an IdentifierReference)"
                    ),
                    range: Some((it.span.start, it.span.end)),
                    help: Some(
                        "delete a property of an object instead (`delete obj.prop` or \
                         `delete obj[key]`)"
                            .to_string(),
                    ),
                });
            }
            // §13.5.1.1: `delete MemberExpression.PrivateName` and
            // `delete CallExpression.PrivateName` are always Syntax
            // Errors (mode-independent — class bodies are strict
            // anyway, but the rule also rejects the construct in any
            // surrounding scope reachable to a `#name`).
            if let Some(span) = unwrap_parens_private_field_delete_span(&it.argument) {
                self.diagnostics.push(SyntaxDiagnostic {
                    code: "DELETE_PRIVATE_FIELD".to_string(),
                    message: "SyntaxError: cannot `delete` a member of an object's private field \
                         (`delete obj.#name` / `delete expr().#name` are early errors per \
                         §13.5.1.1)"
                        .to_string(),
                    range: Some((span.start, span.end)),
                    help: Some(
                        "private fields cannot be removed; use `obj.#name = undefined` to \
                         clear the slot value if needed"
                            .to_string(),
                    ),
                });
            }
        }
    }

    pub(crate) fn enter_string_literal<'a>(&mut self, it: &StringLiteral<'a>) {
        if !self.is_strict() {
            return;
        }
        let Some(raw) = it.raw else {
            return;
        };
        if let Some((rel_start, rel_end)) = find_legacy_string_escape(raw.as_str()) {
            let abs_start = it.span.start + rel_start as u32;
            let abs_end = it.span.start + rel_end as u32;
            self.diagnostics.push(SyntaxDiagnostic {
                code: "STRICT_LEGACY_ESCAPE".to_string(),
                message:
                    "SyntaxError: legacy octal or non-octal-decimal escape sequence is not allowed in strict mode string literal"
                        .to_string(),
                range: Some((abs_start, abs_end)),
                help: Some(
                    "use the `\\xNN` or `\\uNNNN` escape forms in strict mode code".to_string(),
                ),
            });
        }
    }

    /// Around a field initializer: it runs as a method of the class, so it
    /// may name `super` but never call it.
    pub(crate) fn enter_property_definition_value(&mut self) {
        self.bindings.push(ThisBinding {
            super_property: true,
            arguments_restriction: Some(ArgumentsRestriction::Field),
            ..Default::default()
        });
    }

    pub(crate) fn leave_property_definition_value(&mut self) {
        self.bindings.pop();
    }

    pub(crate) fn enter_class(&mut self) {
        self.strict_stack.push(true);
    }

    /// Before the class body, after its heritage: §15.7.1 evaluates the
    /// heritage in the outer private environment; the body sees the
    /// class's own names too.
    pub(crate) fn enter_class_body<'a>(&mut self, it: &Class<'a>) {
        self.check_private_bound_names(it);
        self.class_is_derived.push(it.heritage.is_some());
    }

    pub(crate) fn leave_class_body(&mut self) {
        self.class_is_derived.pop();
        if let Some(stack) = &mut self.private_names {
            stack.pop();
        }
    }

    pub(crate) fn leave_class(&mut self) {
        self.strict_stack.pop();
    }

    pub(crate) fn enter_call_expression<'a>(&mut self, it: &oxc_ast::ast::CallExpression<'a>) {
        if let Expression::Super(sup) = &it.callee {
            if !self.bindings.last().is_some_and(|scope| scope.super_call) {
                self.diagnostics.push(SyntaxDiagnostic {
                    code: "SUPER_CALL_OUTSIDE_DERIVED_CONSTRUCTOR".to_string(),
                    message: "SyntaxError: `super()` is only valid in a derived class constructor (§15.7.1)"
                        .to_string(),
                    range: Some((sup.span.start, sup.span.end)),
                    help: None,
                });
            }
            // The callee is the call's own `super`, not a SuperProperty.
            self.super_call_callee = Some(sup.span.start);
        }
    }
}

/// Strict-mode FutureReservedWords flagged by §13.1.1 Static
/// Semantics: Early Errors for BindingIdentifier. The StringValue of
/// the IdentifierName cannot be any of these in strict-mode code,
/// regardless of whether the source uses a Unicode escape sequence
/// — oxc stores the cooked name, so `class let {}` lands here
/// with name="let".
///
/// `yield` is included because the §13.1.1 rule applies in strict
/// scopes even outside generators (the contextual keyword status
/// promotes to a hard reservation under strict-mode semantics).
/// `eval` and `arguments` are repeated so a single helper covers
/// both the §12.7.1 simple-assignment-target rule and the §13.1.1
/// binding rule.
const STRICT_RESERVED_BINDING_NAMES: &[&str] = &[
    "eval",
    "arguments",
    "implements",
    "interface",
    "let",
    "package",
    "private",
    "protected",
    "public",
    "static",
    "yield",
];

#[inline]
fn is_reserved_strict_binding_name(name: &str) -> bool {
    STRICT_RESERVED_BINDING_NAMES.contains(&name)
}

/// Unwrap any number of `ParenthesizedExpression` layers and return
/// the bare identifier name if the resulting expression is an
/// IdentifierReference.
///
/// ECMA-262 §13.5.1.1 Static Semantics: Early Errors flags
/// `delete UnaryExpression` whenever the UnaryExpression is a
/// PrimaryExpression :: IdentifierReference, regardless of how many
/// `(` `)` cover groups wrap it. The check must therefore peel
/// parens before matching.
fn unwrap_parens_identifier<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    let mut cursor = expr;
    loop {
        match cursor {
            Expression::Identifier(id) => return Some(id.name.as_str()),
            Expression::ParenthesizedExpression(inner) => {
                cursor = &inner.expression;
            }
            _ => return None,
        }
    }
}

/// Detect `delete <expr>.#<priv>` (parens-tolerant). Returns the
/// span of the offending `PrivateFieldExpression` so the diagnostic
/// can point at the private name.
///
/// ECMA-262 §13.5.1.1 Static Semantics: Early Errors:
/// > It is a Syntax Error if the derived UnaryExpression is
/// > MemberExpression :: MemberExpression `.` PrivateIdentifier or
/// > CallExpression :: CallExpression `.` PrivateIdentifier.
///
/// Both AST shapes serialize to `PrivateFieldExpression` in oxc, so
/// one branch covers both. The rule is mode-independent — class
/// bodies are strict by §10.2.10 anyway, but the early error also
/// applies wherever a private name is reachable.
fn unwrap_parens_private_field_delete_span<'a>(expr: &'a Expression<'a>) -> Option<oxc_span::Span> {
    let mut cursor = expr;
    loop {
        match cursor {
            Expression::PrivateFieldExpression(pf) => return Some(pf.span),
            Expression::ParenthesizedExpression(inner) => cursor = &inner.expression,
            _ => return None,
        }
    }
}

/// Locate the first `LegacyOctalEscapeSequence` or
/// `NonOctalDecimalEscapeSequence` inside a raw string-literal source
/// fragment (including the enclosing quotes).
///
/// Returns the relative byte range of the offending escape so the
/// caller can map it back to absolute source positions via
/// [`oxc_span::Span::start`].
///
/// # Algorithm (ECMA-262 §12.9.4.1 Static Semantics: Early Errors)
/// Walk the raw bytes with a backslash flag. On encountering an
/// unescaped `\`:
/// - `\` followed by `1..=9` is always rejected
///   (LegacyOctalEscapeSequence for `1..=7`, NonOctalDecimalEscapeSequence
///   for `8..=9`).
/// - `\0` followed by an ASCII digit is rejected
///   (`\05`, `\012`, ... — LegacyOctalEscapeSequence variant
///   starting with the `0` octet).
/// - `\0` followed by anything else (or end of string) is the legal
///   `<NUL>` escape and is skipped.
/// - `\\` consumes both bytes (escaped backslash, not a new escape
///   start).
/// - All other escapes (`\n`, `\t`, `\x..`, `\u..`, `\'`, `\"`, ...)
///   skip the two-byte escape pair.
///
/// Byte-level scanning is safe because every relevant prefix is
/// pure ASCII; multi-byte UTF-8 sequences cannot start with `\` or
/// an ASCII digit.
fn find_legacy_string_escape(raw: &str) -> Option<(usize, usize)> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 >= bytes.len() {
            i += 1;
            continue;
        }
        let next = bytes[i + 1];
        match next {
            b'\\' => i += 2,
            b'1'..=b'9' => return Some((i, i + 2)),
            b'0' => {
                if let Some(&after) = bytes.get(i + 2)
                    && after.is_ascii_digit()
                {
                    return Some((i, i + 3));
                }
                i += 2;
            }
            _ => i += 2,
        }
    }
    None
}

/// Detect `LegacyOctalIntegerLiteral` and `NonOctalDecimalIntegerLiteral`
/// raw source forms.
///
/// Both productions begin with `0` followed immediately by an ASCII
/// digit. Modern integer prefixes (`0x`, `0o`, `0b`), the `0n`
/// BigInt suffix, fractional / exponent forms (`0.5`, `0e1`), and
/// the bare `0` literal are excluded by checking that the second
/// character is in `0..=9`.
fn is_legacy_numeric_form(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'0' {
        return false;
    }
    bytes[1].is_ascii_digit()
}

/// Labels, statement positions and static-block restrictions.
#[derive(Default)]
pub(crate) struct ControlValidator {
    /// §8.4.1 ContainsDuplicateLabels — the chain of label names
    /// currently enclosing the visit position. Cleared across
    /// function boundaries (labels do not cross them).
    label_stack: Vec<String>,
    /// `true` while inside a `static { … }` body (not crossing a
    /// nested function boundary) — §15.7.1 makes `await` a Syntax
    /// Error there.
    in_static_block: bool,
    /// The label chain and static-block state of each enclosing label
    /// scope, restored when it closes.
    label_scopes: Vec<(Vec<String>, bool)>,
    diagnostics: Vec<SyntaxDiagnostic>,
}

/// §13.3 — `ImportCall` is a `CallExpression`, never a `MemberExpression`,
/// so a `new` operand may not reach one through a property-access chain
/// (`new import('').prop`). Parentheses promote the call to a
/// `PrimaryExpression` and make the chain legal, so the walk stops at
/// `ParenthesizedExpression`. oxc rejects the bare `new import('')` form
/// itself; this covers the member-chain forms it accepts.
fn new_callee_reaches_import_call(mut callee: &Expression<'_>) -> Option<(u32, u32)> {
    loop {
        match callee {
            Expression::ImportExpression(import) => {
                return Some((import.span.start, import.span.end));
            }
            Expression::StaticMemberExpression(member) => callee = &member.object,
            Expression::ComputedMemberExpression(member) => callee = &member.object,
            Expression::PrivateFieldExpression(member) => callee = &member.object,
            _ => return None,
        }
    }
}

/// Node hooks of the pass, driven by the unit's one analysis walk
/// (`crate::capture`): each `enter_*` runs before the node's children are
/// walked and each `leave_*` after.
impl ControlValidator {
    pub(crate) fn enter_new_expression<'a>(&mut self, it: &oxc_ast::ast::NewExpression<'a>) {
        if let Some(range) = new_callee_reaches_import_call(&it.callee) {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "NEW_TARGETS_IMPORT_CALL".to_string(),
                message: "SyntaxError: `new` cannot target a dynamic import call \
                          (§13.3 — ImportCall is not a MemberExpression)"
                    .to_string(),
                range: Some(range),
                help: Some("wrap the import() call in parentheses".to_string()),
            });
        }
    }

    pub(crate) fn enter_labeled_statement<'a>(&mut self, it: &oxc_ast::ast::LabeledStatement<'a>) {
        let name = it.label.name.as_str();
        if self.label_stack.iter().any(|l| l == name) {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "DUPLICATE_LABEL".to_string(),
                message: format!(
                    "SyntaxError: label `{name}` duplicates an enclosing label (§8.4.1)"
                ),
                range: Some((it.span.start, it.span.end)),
                help: None,
            });
        }
        self.label_stack.push(name.to_string());
    }

    pub(crate) fn leave_labeled_statement<'a>(&mut self, _it: &oxc_ast::ast::LabeledStatement<'a>) {
        self.label_stack.pop();
    }

    pub(crate) fn enter_with_statement<'a>(&mut self, it: &oxc_ast::ast::WithStatement<'a>) {
        // §14.11.1 — the with body cannot be a (labelled) function
        // declaration.
        let mut body = &it.body;
        loop {
            match body {
                Statement::FunctionDeclaration(f) => {
                    self.diagnostics.push(SyntaxDiagnostic {
                        code: "WITH_BODY_FUNCTION_DECL".to_string(),
                        message:
                            "SyntaxError: function declarations are not allowed as the body of a `with` statement (§14.11.1)"
                                .to_string(),
                        range: Some((f.span.start, f.span.end)),
                        help: None,
                    });
                    break;
                }
                Statement::LabeledStatement(l) => {
                    body = &l.body;
                }
                _ => break,
            }
        }
    }

    pub(crate) fn enter_static_block(&mut self) {
        self.enter_label_scope(true);
    }

    pub(crate) fn enter_await_expression<'a>(&mut self, it: &oxc_ast::ast::AwaitExpression<'a>) {
        if self.in_static_block {
            self.diagnostics.push(SyntaxDiagnostic {
                code: "STATIC_BLOCK_AWAIT".to_string(),
                message: "SyntaxError: `await` is not allowed in a class static block (§15.7.1)"
                    .to_string(),
                range: Some((it.span.start, it.span.end)),
                help: None,
            });
        }
    }

    pub(crate) fn enter_function(&mut self) {
        self.enter_label_scope(false);
    }
    pub(crate) fn enter_arrow_function_expression<'a>(&mut self, it: &ArrowFunctionExpression<'a>) {
        // An async arrow's `await` is its own, whatever block the arrow sits
        // in: a static block's restriction stops at the arrow (§15.7.1
        // ContainsAwait does not look into an AsyncArrowFunction).
        let in_static_block = !it.r#async && self.in_static_block;
        self.enter_label_scope(in_static_block);
    }

    /// Open a scope labels do not cross (a function, arrow or static block),
    /// whose code is or is not static-block code.
    fn enter_label_scope(&mut self, in_static_block: bool) {
        let labels = std::mem::take(&mut self.label_stack);
        let outer_static = std::mem::replace(&mut self.in_static_block, in_static_block);
        self.label_scopes.push((labels, outer_static));
    }

    pub(crate) fn leave_label_scope(&mut self) {
        if let Some((labels, outer_static)) = self.label_scopes.pop() {
            self.label_stack = labels;
            self.in_static_block = outer_static;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_legacy_octal_forms() {
        assert!(is_legacy_numeric_form("00"));
        assert!(is_legacy_numeric_form("010"));
        assert!(is_legacy_numeric_form("0123"));
        // NonOctalDecimalIntegerLiteral
        assert!(is_legacy_numeric_form("08"));
        assert!(is_legacy_numeric_form("089"));
    }

    #[test]
    fn ignores_modern_numeric_forms() {
        assert!(!is_legacy_numeric_form("0"));
        assert!(!is_legacy_numeric_form("0x1F"));
        assert!(!is_legacy_numeric_form("0o17"));
        assert!(!is_legacy_numeric_form("0b101"));
        assert!(!is_legacy_numeric_form("0n"));
        assert!(!is_legacy_numeric_form("0.5"));
        assert!(!is_legacy_numeric_form("0e1"));
        assert!(!is_legacy_numeric_form("123"));
        assert!(!is_legacy_numeric_form(""));
    }

    #[test]
    fn detects_legacy_string_escapes() {
        // \1..\7 — LegacyOctalEscapeSequence
        assert!(find_legacy_string_escape("\"\\1\"").is_some());
        assert!(find_legacy_string_escape("'\\7'").is_some());
        // \05 — LegacyOctalEscapeSequence starting with 0
        assert!(find_legacy_string_escape("\"\\05\"").is_some());
        assert!(find_legacy_string_escape("\"\\012\"").is_some());
        // \8, \9 — NonOctalDecimalEscapeSequence
        assert!(find_legacy_string_escape("\"\\8\"").is_some());
        assert!(find_legacy_string_escape("\"\\9\"").is_some());
        // Mid-string occurrence
        assert!(find_legacy_string_escape("\"abc\\1def\"").is_some());
    }

    #[test]
    fn ignores_modern_string_escapes() {
        // Bare NUL — allowed when followed by non-digit / end.
        assert!(find_legacy_string_escape("\"\\0\"").is_none());
        // Standard escapes.
        for s in [
            "\"\\n\"", "\"\\t\"", "\"\\r\"", "\"\\b\"", "\"\\f\"", "\"\\v\"",
        ] {
            assert!(find_legacy_string_escape(s).is_none(), "rejected {s}");
        }
        // Hex / unicode escapes.
        assert!(find_legacy_string_escape("\"\\x41\"").is_none());
        assert!(find_legacy_string_escape("\"\\u0041\"").is_none());
        assert!(find_legacy_string_escape("\"\\u{41}\"").is_none());
        // Escaped backslash — must not be treated as a fresh escape.
        assert!(find_legacy_string_escape("\"\\\\1\"").is_none());
        assert!(find_legacy_string_escape("\"\\\\\"").is_none());
        // Quoted regular text.
        assert!(find_legacy_string_escape("\"hello world\"").is_none());
        assert!(find_legacy_string_escape("''").is_none());
    }
}
