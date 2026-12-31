//! Body compile of a lazily compiled function.
//!
//! A script or module compiled with [`CompileOptions::Lazy`]
//! lowers each function that does not run as soon as it is created to a
//! [`otter_bytecode::LazyFunction`] record: the call-visible shape plus a
//! placeholder body. The VM compiles the real body on the function's first
//! call through [`compile_lazy_function`]. Within a source scope it may use
//! the original AST and binding analysis. Otherwise it parses the range
//! inside a wrapper restoring the syntactic context (method, accessor,
//! async/generator arrow or strict code). Both lower against the closure's
//! context chain the way a direct eval body is lowered against its caller's.
//!
//! # Contents
//! - [`CompileOptions`] — per-unit compile policy.
//! - [`LazyCompileRequest`] / [`compile_lazy_function`] — the body compile.
//!
//! # Invariants
//! - The produced module's function 0 is the requested function; its
//!   nested functions follow and may be lazy again.
//! - Every span in the produced module is a byte offset into the original
//!   module source, as if the function had been compiled with its unit.
//!   Wrapper instruction positions are translated as they are encoded.
//! - The produced module carries no function source: [[SourceText]] ranges
//!   index the source the requesting chunk already holds.
//! - Outer bindings resolve only through the chain: capture analysis of the
//!   enclosing unit already moved every binding the body reaches into a
//!   context slot.
//! - The owning source supplies bindings and resolved targets on every body
//!   compile. Nested lazy records never copy their module's tables.
//!
//! # See also
//! - `functions` for the lazy record (`push_lazy_function`).
//! - `entry::inherit_caller_scopes` for the chain-derived state.

use crate::compiler::LazyUnit;
use crate::*;
use otter_bytecode::{LazyCompileRequest, LazyForm, LazyFunction, LazyMethodKind};

/// Per-unit compile policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompileOptions {
    /// Compile all functions with the source unit.
    #[default]
    Eager,
    /// Defer functions that do not run as soon as they are created.
    Lazy,
    /// Compile functions created directly by the unit's entry, such as a
    /// CommonJS wrapper. Their cold descendants may still compile lazily.
    LazyNested,
}

/// Compile the body of a lazily compiled function.
///
/// # Errors
/// Returns [`CompileError`] when the record names no lazy body, its range
/// does not slice the source, or the body fails to lower.
pub fn compile_lazy_function(
    request: LazyCompileRequest<'_>,
) -> Result<BytecodeModule, CompileError> {
    let function = request.function;
    let lazy = function.lazy.ok_or_else(|| CompileError::Unsupported {
        node: "lazy compile of a function that has a body".to_string(),
        span: function.span,
    })?;
    let (start, end) = lazy.range;
    let text = request
        .source
        .get(start as usize..end as usize)
        .ok_or_else(|| CompileError::Unsupported {
            node: "lazy function range outside its source".to_string(),
            span: lazy.range,
        })?;
    let kind = match (lazy.typescript, lazy.jsx) {
        (false, false) => SyntaxSourceKind::JavaScript,
        (false, true) => SyntaxSourceKind::JavaScriptJsx,
        (true, false) => SyntaxSourceKind::TypeScript,
        (true, true) => SyntaxSourceKind::TypeScriptJsx,
    };
    let (mut module, shift) =
        if let Some(module) = crate::prepared_eval::lower_cached(&request, lazy, kind) {
            (module?, None)
        } else {
            let (prefix, suffix) = wrapper(function, &lazy);
            let mut wrapped = String::with_capacity(prefix.len() + text.len() + suffix.len());
            wrapped.push_str(&prefix);
            wrapped.push_str(text);
            wrapped.push_str(suffix);
            // Functions inside whose facts the record carries are left unparsed.
            let delta = i64::from(u32::try_from(prefix.len()).expect("wrapper prefix is short"))
                - i64::from(start);
            let skips = function.preparse.as_deref().map(|preparse| {
                let (table, blanks) = crate::preparse::SkipTable::new(preparse, delta);
                crate::preparse::blank(&mut wrapped, &blanks);
                table
            });
            let goal = if lazy.module_goal {
                otter_syntax::SourceGoal::Module
            } else {
                otter_syntax::SourceGoal::Script
            };
            // Wrapper-local offset `o` maps to source offset `o + shift`; every
            // node the body compile reads lies inside the function's own text.
            let prefix_len = u32::try_from(prefix.len()).expect("wrapper prefix is short");
            let shift = Shift {
                from: prefix_len,
                to: start,
            };
            let module = otter_syntax::with_program_goal(&wrapped, kind, goal, |program| {
                lower(program, &request, lazy, kind, skips, shift)
            })
            .map_err(CompileError::from)??;
            (module, Some(shift))
        };
    crate::entry::attach_source_text(&mut module, request.source, true, shift);
    let first = module
        .functions
        .first_mut()
        .expect("the requested function is function 0");
    first.name.clone_from(&function.name);
    first.span = function.span;
    first.source_text_range = function.source_text_range;
    Ok(module)
}

/// Source offset translation from the wrapper back to the module source.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shift {
    from: u32,
    to: u32,
}

impl Shift {
    fn offset(self, offset: u32) -> u32 {
        offset.saturating_sub(self.from).saturating_add(self.to)
    }

    pub(crate) fn span(self, span: (u32, u32)) -> (u32, u32) {
        (self.offset(span.0), self.offset(span.1))
    }

    pub(crate) fn function(self, function: &mut Function) {
        function.span = self.span(function.span);
        function.source_text_span = function.source_text_span.map(|span| self.span(span));
        if let Some(lazy) = &mut function.lazy {
            lazy.range = self.span(lazy.range);
        }
        if let Some(preparse) = &mut function.preparse {
            crate::preparse::shift_all(
                &mut preparse.skipped,
                i64::from(self.to) - i64::from(self.from),
            );
        }
    }
}

/// Text around the function's range that parses it back into the
/// syntactic context it was written in.
fn wrapper(function: &Function, lazy: &LazyFunction) -> (String, &'static str) {
    let mut prefix = String::new();
    // Class bodies and module code are strict without saying so.
    if lazy.outer_strict && !lazy.module_goal && !matches!(lazy.form, LazyForm::ClassMethod(_)) {
        prefix.push_str("\"use strict\";");
    }
    let method_head = |kind: LazyMethodKind| match kind {
        LazyMethodKind::Getter => "get m",
        LazyMethodKind::Setter => "set m",
        LazyMethodKind::Method => match (function.is_async, function.is_generator) {
            (true, true) => "async *m",
            (true, false) => "async m",
            (false, true) => "*m",
            (false, false) => "m",
        },
    };
    let suffix = match lazy.form {
        LazyForm::Function => {
            prefix.push('(');
            ")"
        }
        LazyForm::FunctionDeclaration => "",
        LazyForm::Arrow {
            enclosing_async,
            enclosing_generator,
            ..
        } => {
            // A function around the arrow gives `new.target` a meaning and
            // `await` / `yield` the one they had where the arrow was written.
            prefix.push_str(match (enclosing_async, enclosing_generator) {
                (true, true) => "(async function*(){(",
                (true, false) => "(async function(){(",
                (false, true) => "(function*(){(",
                (false, false) => "(function(){(",
            });
            ")})"
        }
        LazyForm::ObjectMethod(kind) => {
            prefix.push_str("({");
            prefix.push_str(method_head(kind));
            "})"
        }
        LazyForm::ClassMethod(kind) => {
            prefix.push_str("(class{");
            prefix.push_str(method_head(kind));
            "})"
        }
    };
    (prefix, suffix)
}

/// The function node the wrapper parsed back.
pub(crate) enum Target<'b, 'a> {
    Function(&'b oxc_ast::ast::Function<'a>),
    Arrow(&'b oxc_ast::ast::ArrowFunctionExpression<'a>),
}

fn parenthesized<'b, 'a>(expression: &'b Expression<'a>) -> &'b Expression<'a> {
    match expression {
        Expression::ParenthesizedExpression(inner) => parenthesized(&inner.expression),
        other => other,
    }
}

fn find_target<'b, 'a>(program: &'b Program<'a>, form: LazyForm) -> Option<Target<'b, 'a>> {
    if form == LazyForm::FunctionDeclaration {
        return match program.body.first() {
            Some(Statement::FunctionDeclaration(function)) => Some(Target::Function(function)),
            _ => None,
        };
    }
    let Some(Statement::ExpressionStatement(statement)) = program.body.first() else {
        return None;
    };
    let outer = parenthesized(&statement.expression);
    match form {
        LazyForm::Function | LazyForm::FunctionDeclaration => match outer {
            Expression::FunctionExpression(function) => Some(Target::Function(function)),
            _ => None,
        },
        LazyForm::Arrow { .. } => {
            let Expression::FunctionExpression(wrapper) = outer else {
                return None;
            };
            let Some(Statement::ExpressionStatement(inner)) =
                wrapper.body.as_ref()?.statements.first()
            else {
                return None;
            };
            match parenthesized(&inner.expression) {
                Expression::ArrowFunctionExpression(arrow) => Some(Target::Arrow(arrow)),
                _ => None,
            }
        }
        LazyForm::ObjectMethod(_) => {
            let Expression::ObjectExpression(object) = outer else {
                return None;
            };
            let Some(oxc_ast::ast::ObjectPropertyKind::ObjectProperty(property)) =
                object.properties.first()
            else {
                return None;
            };
            match &property.value {
                Expression::FunctionExpression(function) => Some(Target::Function(function)),
                _ => None,
            }
        }
        LazyForm::ClassMethod(_) => {
            let Expression::ClassExpression(class) = outer else {
                return None;
            };
            let Some(oxc_ast::ast::ClassElement::MethodDefinition(method)) =
                class.body.body.first()
            else {
                return None;
            };
            Some(Target::Function(&method.value))
        }
    }
}

fn lower(
    program: &Program<'_>,
    request: &LazyCompileRequest<'_>,
    lazy: LazyFunction,
    kind: SyntaxSourceKind,
    skips: Option<crate::preparse::SkipTable>,
    shift: Shift,
) -> Result<BytecodeModule, CompileError> {
    let target = find_target(program, lazy.form).ok_or_else(|| CompileError::Unsupported {
        node: "lazy function text does not parse back into its form".to_string(),
        span: lazy.range,
    })?;
    let capture = Rc::new(capture::CaptureFacts::of_unit_skipping(
        &program.body,
        skips.as_ref(),
    ));
    lower_target(target, request, lazy, kind, capture, skips, Some(shift))
}

pub(crate) fn lower_target(
    target: Target<'_, '_>,
    request: &LazyCompileRequest<'_>,
    lazy: LazyFunction,
    kind: SyntaxSourceKind,
    capture: Rc<capture::CaptureFacts>,
    skips: Option<crate::preparse::SkipTable>,
    span_shift: Option<Shift>,
) -> Result<BytecodeModule, CompileError> {
    let function = request.function;
    let module = Rc::new(RefCell::new(ModuleBuilder::default()));
    module.borrow_mut().span_shift = span_shift;
    // The creating frame, reduced to what the body compile reads from it:
    // strictness and the lexical context of an arrow. The unit owns
    // imports independently of this synthetic frame.
    let mut top = FunctionContext::new(Rc::clone(&module))
        .with_strict(lazy.outer_strict)
        .with_module_url(request.module_url);
    top.closure_context_empty = request.chain.scopes.is_empty();
    if let LazyForm::Arrow {
        enclosing_async,
        enclosing_generator,
        new_target_allowed,
        in_field_initializer,
    } = lazy.form
    {
        top.is_async = enclosing_async;
        top.is_generator = enclosing_generator;
        top.new_target_allowed = new_target_allowed;
        top.in_field_initializer = in_field_initializer;
        top.super_binding = lazy.super_binding;
        if lazy.super_binding.allows_call() {
            top.this_binding = crate::function_context::ThisBinding::Outer;
        }
    }
    let mut cx = Compiler::new(top, capture);
    cx.environment = request.environment;
    cx.resolutions = request.resolutions;
    cx.skips = skips.map(Rc::new);
    crate::entry::inherit_caller_scopes(&mut cx, request.chain);
    cx.lazy_unit = Some(LazyUnit {
        module_goal: lazy.module_goal,
        typescript: matches!(
            kind,
            SyntaxSourceKind::TypeScript | SyntaxSourceKind::TypeScriptJsx
        ),
        jsx: matches!(
            kind,
            SyntaxSourceKind::JavaScriptJsx | SyntaxSourceKind::TypeScriptJsx
        ),
        // The requested body is the sole top-level function in this unit.
        top_level_eager: true,
    });
    if let Some(environment) = request.environment {
        cx.script_global_lexicals = environment.script_lexicals.iter().cloned().collect();
    }
    if function.is_method {
        cx.next_method_home = lazy.super_binding;
    }
    let spec = match target {
        Target::Function(node) => crate::functions::FunctionSpec {
            name: &function.name,
            params: &node.params,
            body: node.body.as_deref().map(crate::body::Body::Block),
            span: (node.span.start, node.span.end),
            is_async: node.r#async,
            is_generator: node.generator,
            force_strict: false,
            is_arrow: false,
            nfe_self: lazy.self_binding,
            constructor: None,
        },
        Target::Arrow(node) => crate::functions::FunctionSpec {
            name: &function.name,
            params: &node.params,
            body: Some(crate::body::Body::Arrow(&node.body)),
            span: (node.span.start, node.span.end),
            is_async: node.r#async,
            is_generator: false,
            force_strict: false,
            is_arrow: true,
            nfe_self: false,
            constructor: None,
        },
    };
    crate::functions::compile_function_impl(&mut cx, spec)?;
    drop(cx);
    let ModuleBuilder {
        functions,
        constants,
        template_sites,
        ..
    } = Rc::try_unwrap(module)
        .expect("module builder should be uniquely owned at finalize")
        .into_inner();
    Ok(BytecodeModule {
        module: request.module_url.to_string(),
        template_sites,
        source_kind: bytecode_source_kind(kind),
        functions,
        constants,
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    })
}

#[cfg(test)]
#[path = "lazy_tests.rs"]
mod tests;
