//! Public and internal entry points for script and module compilation.
//!
//! # Contents
//! - source parsing entry points ([`compile_script_source`],
//!   [`compile_eval_source`], [`compile_module_program`])
//! - borrowed AST lowering of script, eval, and module bodies
//! - direct-eval variable-environment targets and step-3 conflict checks
//! - module metadata assembly
//!
//! # Invariants
//! - The first function record is the entry function for the produced bytecode module.
//! - A direct eval's `<main>` reads its caller's context chain through
//!   `LoadClosureContext`; caller bindings resolve by static hop counts over
//!   the [`EvalCallerChain`] descriptors, and a sloppy body's `var`s bind in
//!   the caller's variable scope (a static slot or its eval extension).
//! - `<module-init>`'s scope 0 is the Module scope: descriptor 0, allocated
//!   by the runtime and shared by the link and evaluation invocations.
//!
//! # See also
//! - `errors` and `module_state`

use crate::*;
use otter_bytecode::{EvalCallerChain, EvalGoal};
use otter_resource::CompileSource;

impl Compiler<'_> {
    /// Once the entry frame closes, all class declarations are known.
    fn finish_entry(mut self, kind: &str) -> Result<(), CompileError> {
        let frame = self.pop();
        let module = Rc::clone(&frame.module);
        self.finish_body(frame, 0, kind)?;
        self.class_hints.resolve(&mut module.borrow_mut().functions);
        Ok(())
    }
}

/// Compile source text through a single OXC parse.
///
/// This is the runtime hot path for scripts that do not need to inspect the AST
/// before lowering. Use [`compile_script_program`] when a caller already has a
/// borrowed OXC program from [`otter_syntax::with_program`].
///
/// # Errors
/// Returns [`CompileError`] when parsing fails or the AST contains constructs
/// outside the foundation subset.
pub fn compile_script_source(
    source: &str,
    kind: SyntaxSourceKind,
    module_specifier: &str,
) -> Result<BytecodeModule, CompileError> {
    compile_script_source_with_forced_strict(source, kind, module_specifier, false)
}

/// Compile a classic-script source whose embedder permits top-level
/// `await` (REPL-style snippet APIs). Parses with the Module goal so
/// top-level `await` suspends, while lowering stays on the script
/// pipeline: the produced `<main>` is async when the body awaits and
/// the runtime drives it through its async entry promise.
///
/// # Errors
/// Returns [`CompileError`] when parsing fails or lowering rejects the AST.
pub fn compile_script_source_with_top_level_await(
    source: &str,
    kind: SyntaxSourceKind,
    module_specifier: &str,
) -> Result<BytecodeModule, CompileError> {
    with_program(source, kind, |program| {
        compile_program(program, kind, module_specifier, false, None)
    })
    .map_err(CompileError::from)?
}

/// Compile source text with an optional inherited strict-mode
/// override. Direct eval uses this to model ECMA-262's caller
/// strictness inheritance without rewriting source text.
///
/// # Errors
/// Returns [`CompileError`] when parsing fails or lowering rejects the AST.
pub fn compile_script_source_with_forced_strict(
    source: &str,
    kind: SyntaxSourceKind,
    module_specifier: &str,
    force_strict: bool,
) -> Result<BytecodeModule, CompileError> {
    // §16.1 Script goal: `await` stays a plain identifier and
    // `import` / `export` declarations are early syntax errors.
    otter_syntax::with_program_goal(source, kind, otter_syntax::SourceGoal::Script, |program| {
        compile_program(program, kind, module_specifier, force_strict, None)
    })
    .map_err(CompileError::from)?
}

/// Compile an `eval` / `new Function` body. Differs from script
/// compilation in two details: a *strict* eval body gets its own
/// variable environment (§19.2.1.1), so top-level `var` / `function`
/// declarations don't mirror onto the global object; and when the
/// direct-eval call site's variable environment binds `arguments`
/// (`forbid_var_arguments`), a sloppy body var-declaring `arguments`
/// is an early SyntaxError (§19.2.1.3 EvalDeclarationInstantiation).
///
/// [`EvalGoal::Direct`] supplies the lexical chain the entry closure reads
/// through `LoadClosureContext`. Other goals have no caller bindings.
///
/// `options` may leave the body's functions lazy; a body that only parses
/// inside the `super` / `new.target` wrapper compiles them eagerly, since
/// its spans index the wrapper rather than the text the VM keeps.
///
/// # Errors
/// Returns [`CompileError`] when parsing fails or lowering rejects the AST.
pub fn compile_eval_source(
    input: CompileSource<'_>,
    kind: SyntaxSourceKind,
    module_specifier: &str,
    goal: EvalGoal<'_>,
    options: CompileOptions,
) -> Result<BytecodeModule, CompileError> {
    // §19.2.1.1 PerformEval parses the body with the Script goal.
    // A `super` reference parses cleanly and is rejected by our own
    // semantic pass (inner `Err`), whereas oxc rejects `new.target` at
    // parse time (outer `Err`). Flatten both into one `CompileError` so
    // the wrap-and-retry below can recover either.
    let flags = goal.flags();
    let source = input.text();
    let source_is_linked = matches!(input, CompileSource::Scoped { .. });
    let compile = |program: &Program<'_>| {
        // A parse the compatibility retry patched indexes the patched
        // text, which a later body compile cannot reparse.
        let lazy = if program.source_text.len() == source.len() {
            lazy_unit(options, kind, false)
        } else {
            None
        };
        let mut parts = ProgramParts::of(program);
        parts.linked_source = source_is_linked && std::ptr::eq(program.source_text, source);
        compile_program_parts(parts, kind, module_specifier, ProgramMode::Eval(goal), lazy)
    };
    if options != CompileOptions::Eager
        && matches!(kind, SyntaxSourceKind::JavaScript)
        && matches!(goal, EvalGoal::Indirect)
        && let CompileSource::Scoped {
            source, release, ..
        } = input
        && let Some(result) = crate::prepared_eval::compile_prepared(source, release, kind, compile)
    {
        return result;
    }
    if let EvalGoal::Function {
        parameters_end: end,
    } = goal
    {
        return otter_syntax::with_dynamic_function_program(source, kind, end, compile)
            .map_err(CompileError::from)?
            .map(|(bytecode, _)| bytecode);
    }
    let direct = match otter_syntax::with_program_goal(
        source,
        kind,
        otter_syntax::SourceGoal::Script,
        compile,
    ) {
        Ok(inner) => inner.map(|(bytecode, _)| bytecode),
        Err(parse_err) => Err(CompileError::from(parse_err)),
    };
    match direct {
        Err(CompileError::Syntax { ref messages, .. })
            if (flags.super_binding.allows_property()
                && messages.iter().any(|m| m.contains("super")))
                || (flags.new_target_allowed
                    && messages.iter().any(|m| m.contains("new.target"))) =>
        {
            // §19.2.1.1 — `super` references and `new.target` are legal
            // in eval code whose call site supplies them (methods, field
            // initializers, function bodies). oxc has no allow-super /
            // allow-new-target parse switch for Script goal, so re-parse
            // the body inside a synthetic concise method (which is a
            // non-arrow function with a [[HomeObject]], so both parse)
            // and lower its statements through the ordinary eval
            // pipeline. The wrapper is only a parse vehicle; the
            // extracted statements are compiled with the original eval
            // flags, so runtime binding of `super` / `new.target`
            // resolves against the real caller.
            // A `super()` call only parses inside a derived-class
            // constructor, so a super-call-capable eval re-parses in
            // that shape; everything else uses the concise-method
            // wrapper (which supplies a [[HomeObject]] for `super.x`).
            let wrapped = if flags.super_binding.allows_call() {
                format!("(class extends Object {{ constructor() {{\n{source}\n}} }});")
            } else {
                format!("({{ __otter_eval__() {{\n{source}\n}} }});")
            };
            otter_syntax::with_program_goal(
                &wrapped,
                kind,
                otter_syntax::SourceGoal::Script,
                |program| {
                    let body = if flags.super_binding.allows_call() {
                        extract_wrapped_eval_ctor_body(program)?
                    } else {
                        extract_wrapped_eval_body(program)?
                    };
                    if statements_contain_top_level_return(&body.statements) {
                        return Err(CompileError::Unsupported {
                            node: "SyntaxError: return is not allowed in eval code".to_string(),
                            span: (program.span.start, program.span.end),
                        });
                    }
                    compile_program_parts(
                        ProgramParts {
                            body: &body.statements,
                            directives: &body.directives,
                            span: (program.span.start, program.span.end),
                            strict_directive: body.has_use_strict_directive(),
                            source_text: program.source_text,
                            linked_source: false,
                        },
                        kind,
                        module_specifier,
                        ProgramMode::Eval(goal),
                        None,
                    )
                },
            )
            .map_err(CompileError::from)?
            .map(|(bytecode, _)| bytecode)
        }
        other => other,
    }
}

/// Locate the synthetic derived-ctor wrapper's body:
/// `(class extends Object { constructor() { ... } });`.
fn extract_wrapped_eval_ctor_body<'a, 'b>(
    program: &'b Program<'a>,
) -> Result<&'b oxc_ast::ast::FunctionBody<'a>, CompileError> {
    use oxc_ast::ast::{ClassElement, Expression, Statement};
    let err = || CompileError::Unsupported {
        node: "internal: eval super-wrapper shape mismatch".to_string(),
        span: (program.span.start, program.span.end),
    };
    let Some(Statement::ExpressionStatement(es)) = program.body.first() else {
        return Err(err());
    };
    let mut expr = &es.expression;
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    let Expression::ClassExpression(class) = expr else {
        return Err(err());
    };
    let Some(ClassElement::MethodDefinition(ctor)) = class.body.body.first() else {
        return Err(err());
    };
    ctor.value.body.as_deref().ok_or_else(err)
}

/// Locate the synthetic wrapper's method body:
/// `({ __otter_eval__() { ... } });`.
fn extract_wrapped_eval_body<'a, 'b>(
    program: &'b Program<'a>,
) -> Result<&'b oxc_ast::ast::FunctionBody<'a>, CompileError> {
    use oxc_ast::ast::{Expression, ObjectPropertyKind, Statement};
    let err = || CompileError::Unsupported {
        node: "internal: eval super-wrapper shape mismatch".to_string(),
        span: (program.span.start, program.span.end),
    };
    let Some(Statement::ExpressionStatement(es)) = program.body.first() else {
        return Err(err());
    };
    let mut expr = &es.expression;
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    let Expression::ObjectExpression(obj) = expr else {
        return Err(err());
    };
    let Some(ObjectPropertyKind::ObjectProperty(prop)) = obj.properties.first() else {
        return Err(err());
    };
    let Expression::FunctionExpression(f) = &prop.value else {
        return Err(err());
    };
    f.body.as_deref().ok_or_else(err)
}

/// §19.2.1.1 — `return` stays illegal in eval code even though the
/// wrapper method would let it parse. Walks statements without
/// descending into nested functions.
fn statements_contain_top_level_return(stmts: &[oxc_ast::ast::Statement<'_>]) -> bool {
    use oxc_ast_visit::Visit;
    #[derive(Default)]
    struct ReturnFinder {
        found: bool,
    }
    impl<'a> Visit<'a> for ReturnFinder {
        fn visit_return_statement(&mut self, _: &oxc_ast::ast::ReturnStatement<'a>) {
            self.found = true;
        }
        fn visit_function(
            &mut self,
            _: &oxc_ast::ast::Function<'a>,
            _: oxc_syntax::scope::ScopeFlags,
        ) {
        }
        fn visit_arrow_function_expression(
            &mut self,
            _: &oxc_ast::ast::ArrowFunctionExpression<'a>,
        ) {
        }
    }
    let mut finder = ReturnFinder::default();
    for stmt in stmts {
        finder.visit_statement(stmt);
    }
    finder.found
}

/// Compile source text into the frozen runtime boundary product.
///
/// This is the preferred compiler/runtime contract for loaded script sources.
///
/// # Errors
/// Returns [`CompileError`] when parsing or lowering fails.
pub fn compile_script_source_to_module(
    source: &str,
    kind: SyntaxSourceKind,
    module_specifier: &str,
) -> Result<CompiledModule, CompileError> {
    compile_script_source_to_module_with_options(
        source,
        kind,
        module_specifier,
        CompileOptions::default(),
    )
}

/// [`compile_script_source_to_module`] under an explicit compile policy.
///
/// # Errors
/// Returns [`CompileError`] when parsing or lowering fails.
pub fn compile_script_source_to_module_with_options(
    source: &str,
    kind: SyntaxSourceKind,
    module_specifier: &str,
    options: CompileOptions,
) -> Result<CompiledModule, CompileError> {
    let bytecode = otter_syntax::with_program_goal(
        source,
        kind,
        otter_syntax::SourceGoal::Script,
        |program| {
            // A parse the §13.15.1 call-target retry had to patch indexes
            // the patched text, which a body compile cannot reparse.
            let lazy = if program.source_text.len() == source.len() {
                lazy_unit(options, kind, false)
            } else {
                None
            };
            compile_program(program, kind, module_specifier, false, lazy)
        },
    )
    .map_err(CompileError::from)??;
    CompiledModule::from_bytecode(bytecode)
}

/// The lazy-compile facts of a unit `options` lets compile lazily.
pub(crate) fn lazy_unit(
    options: CompileOptions,
    kind: SyntaxSourceKind,
    module_goal: bool,
) -> Option<crate::compiler::LazyUnit> {
    (options != CompileOptions::Eager).then_some(crate::compiler::LazyUnit {
        module_goal,
        typescript: kind.is_typescript(),
        jsx: matches!(
            kind,
            SyntaxSourceKind::JavaScriptJsx | SyntaxSourceKind::TypeScriptJsx
        ),
        top_level_eager: options == CompileOptions::LazyNested,
    })
}

/// Compile an already parsed OXC program as a script.
///
/// This keeps callers that need a syntax pass for routing or analysis from
/// parsing the same source twice. The caller must pass the same source kind
/// that was used to create `program`.
///
/// # Errors
/// Returns [`CompileError`] when the AST contains constructs outside the
/// foundation subset.
pub fn compile_script_program(
    program: &Program<'_>,
    source_kind: SyntaxSourceKind,
    module_specifier: &str,
    options: CompileOptions,
) -> Result<BytecodeModule, CompileError> {
    compile_program(
        program,
        source_kind,
        module_specifier,
        false,
        lazy_unit(options, source_kind, false),
    )
}

pub(crate) fn compile_program(
    program: &Program<'_>,
    source_kind: SyntaxSourceKind,
    module_specifier: &str,
    force_strict: bool,
    lazy: Option<crate::compiler::LazyUnit>,
) -> Result<BytecodeModule, CompileError> {
    compile_program_parts(
        ProgramParts::of(program),
        source_kind,
        module_specifier,
        ProgramMode::Script { force_strict },
        lazy,
    )
    .map(|(bytecode, _)| bytecode)
}

/// Borrowed program surface: real `Program`s and eval bodies
/// re-parsed through the super-property method wrapper both lower
/// through the same pipeline.
pub(crate) struct ProgramParts<'a, 'b> {
    pub(crate) body: &'b [oxc_ast::ast::Statement<'a>],
    pub(crate) directives: &'b [oxc_ast::ast::Directive<'a>],
    pub(crate) span: (u32, u32),
    pub(crate) strict_directive: bool,
    /// Full source text the program was parsed from. Function spans
    /// are byte offsets into this string, so it backs the §20.2.3.5
    /// [[SourceText]] slice attached to each compiled function.
    pub(crate) source_text: &'a str,
    /// The caller supplies these exact source coordinates when linking.
    linked_source: bool,
}

impl<'a, 'b> ProgramParts<'a, 'b> {
    pub(crate) fn of(program: &'b Program<'a>) -> Self {
        Self {
            body: &program.body,
            directives: &program.directives,
            span: (program.span.start, program.span.end),
            strict_directive: program.has_use_strict_directive(),
            source_text: program.source_text,
            linked_source: false,
        }
    }
}

/// Attach §20.2.3.5 [[SourceText]] to every compiled function as a
/// validated range into one shared module-level source snapshot. The
/// `<main>` script/eval/module entry (function 0) is skipped — it is
/// never observable through `Function.prototype.toString`. Spans that
/// fall outside the source or on a non-char boundary (synthesized
/// functions) leave the range `None`, so `toString` keeps the
/// `NativeFunction` form for them. The snapshot is retained once per
/// module instead of one owned slice per function. A caller that links
/// the exact text already owns that snapshot; only the ranges are needed.
/// Lazy wrappers translate metadata into original coordinates in this
/// same pass. The caller restores the root record's own source range.
pub(crate) fn attach_source_text(
    module: &mut BytecodeModule,
    source: &str,
    linked_source: bool,
    shift: Option<crate::lazy::Shift>,
) {
    let mut any_range = false;
    for (index, function) in module.functions.iter_mut().enumerate() {
        if let Some(shift) = shift {
            shift.function(function);
        }
        if index == 0 {
            continue;
        }
        // A method / accessor reports its `MethodDefinition` source,
        // whose range is wider than the function body `span` (it
        // includes the key and any `get`/`set`/`*`/`async` prefix).
        // Without that explicit range the bare body span would yield a
        // non-parseable fragment, so leave such functions in the
        // `NativeFunction` form until their definition span is recorded.
        let range = match function.source_text_span {
            Some(range) => range,
            None if function.is_method => continue,
            None => function.span,
        };
        let (start, end) = range;
        if start >= end {
            continue;
        }
        if source.get(start as usize..end as usize).is_some() {
            function.source_text_range = Some((start, end));
            any_range = true;
        }
    }
    if any_range && !linked_source {
        module.function_source = Some(source.to_owned().into());
    }
}

/// How a script or eval body lowers.
enum ProgramMode<'c> {
    Script { force_strict: bool },
    Eval(EvalGoal<'c>),
}

/// `true` when `cx` lowers the top level of a sloppy direct eval whose
/// variable environment is a caller function's (§19.2.1.3 step 16): its
/// `var` and function declarations bind in that scope, not locally.
fn in_function_var_env_eval(cx: &Compiler) -> bool {
    cx.stack.len() == 1
        && cx.scopes.len() == 1
        && cx.in_eval
        && !cx.is_strict
        && cx.eval_chain.is_some_and(|chain| chain.var_depth.is_some())
}

/// Variable-scope target of a sloppy direct eval's top-level function
/// declaration named `name`: the caller's static var-scope slot, or its
/// eval extension. `None` outside such an eval body.
pub(crate) fn eval_var_function_target(
    cx: &Compiler,
    name: &str,
) -> Option<crate::compiler::VarTarget> {
    if !in_function_var_env_eval(cx) {
        return None;
    }
    let chain = cx.eval_chain?;
    let var_depth = chain.var_depth?;
    let depth = u16::try_from(var_depth).ok()?;
    let scope = chain.scopes.get(var_depth as usize)?;
    match scope.descriptor.slot_index(name) {
        Some(slot) => Some(crate::compiler::VarTarget::Outer {
            depth,
            slot: slot as u16,
        }),
        None => Some(crate::compiler::VarTarget::Extension { depth }),
    }
}

/// [`eval_var_function_target`] for a declaration instantiated at the eval
/// prologue: an extension target gets its deletable binding now
/// (`DeclareEvalVar`, §19.2.1.3 step 16 / §B.3.2.3).
pub(crate) fn eval_var_declaration_target(
    cx: &mut Compiler,
    name: &str,
    span: (u32, u32),
) -> Option<crate::compiler::VarTarget> {
    let target = eval_var_function_target(cx, name)?;
    if let crate::compiler::VarTarget::Extension { depth } = target {
        let name_idx = cx.intern_string_constant(name);
        cx.emit_ctx(
            Op::DeclareEvalVar,
            [
                Operand::Register(0),
                Operand::ConstIndex(name_idx),
                Operand::Imm32(i32::from(depth)),
            ],
            0,
            crate::scope::CtxReg::Closure,
            span,
        );
    }
    Some(target)
}

/// §19.2.1.3 step 3 — a sloppy direct eval may not hoist a `var` over a
/// lexical declaration between its call site and its variable scope
/// (Annex B.3.4 exempts simple catch parameters). The caller chain's
/// descriptors carry every binding such an eval can see.
fn check_eval_var_conflicts(
    chain: &EvalCallerChain,
    var_names: &[String],
    span: (u32, u32),
) -> Result<(), CompileError> {
    use otter_bytecode::{ScopeKind, SlotKind};
    let last = match chain.var_depth {
        Some(depth) => depth as usize,
        None => chain.scopes.len().saturating_sub(1),
    };
    for (hop, scope) in chain.scopes.iter().enumerate().take(last + 1) {
        if scope.descriptor.kind == ScopeKind::With {
            continue;
        }
        let is_var_scope = chain.var_depth == Some(hop as u32);
        for name in var_names {
            let Some(index) = scope.descriptor.slot_index(name) else {
                continue;
            };
            let slot = &scope.descriptor.slots[index];
            let conflicts = if is_var_scope {
                matches!(slot.kind, SlotKind::Let | SlotKind::Const | SlotKind::Class)
            } else {
                !matches!(slot.kind, SlotKind::CatchParam { simple: true })
            };
            if conflicts {
                return Err(CompileError::Unsupported {
                    node: format!("SyntaxError: Identifier '{name}' has already been declared"),
                    span,
                });
            }
        }
    }
    Ok(())
}

/// `true` when an Annex B block function named `name` is shadowed by a
/// binding between a sloppy direct eval and its variable scope, which
/// skips its var extension (§B.3.2.3 bindingExists).
pub(crate) fn eval_annex_b_blocked(cx: &Compiler, name: &str) -> bool {
    let Some(chain) = cx.eval_chain else {
        return false;
    };
    let last = match chain.var_depth {
        Some(depth) => depth as usize,
        None => chain.scopes.len(),
    };
    chain.scopes.iter().take(last).any(|scope| {
        scope.descriptor.kind != otter_bytecode::ScopeKind::With
            && scope.descriptor.slot_index(name).is_some()
    })
}

/// Private names the classes around a direct eval declare (§19.2.1.1).
fn caller_private_names(chain: Option<&EvalCallerChain>) -> crate::HashSet<String> {
    chain
        .into_iter()
        .flat_map(|chain| chain.scopes.iter())
        .filter(|scope| scope.descriptor.kind == otter_bytecode::ScopeKind::Class)
        .flat_map(|scope| scope.descriptor.slots.iter())
        .filter(|slot| {
            matches!(
                slot.kind,
                otter_bytecode::SlotKind::PrivateName | otter_bytecode::SlotKind::PrivateMethod
            )
        })
        .filter_map(|slot| slot.name.strip_prefix('#').map(str::to_string))
        .collect()
}

/// Direct eval and lazy bodies borrow their enclosing static and object scopes.
pub(crate) fn inherit_caller_scopes<'unit>(
    cx: &mut Compiler<'unit>,
    chain: &'unit EvalCallerChain,
) {
    cx.eval_chain = Some(chain);
    cx.has_with = chain
        .scopes
        .iter()
        .any(|scope| scope.descriptor.kind == otter_bytecode::ScopeKind::With);
}

/// Lower a script or eval body into a stand-alone module whose function 0
/// is `<main>`.
fn compile_program_parts(
    program: ProgramParts<'_, '_>,
    source_kind: SyntaxSourceKind,
    module_specifier: &str,
    mode: ProgramMode<'_>,
    lazy: Option<crate::compiler::LazyUnit>,
) -> Result<(BytecodeModule, Rc<capture::CaptureFacts>), CompileError> {
    let eval_mode = matches!(mode, ProgramMode::Eval(_));
    let function_constructor = matches!(mode, ProgramMode::Eval(EvalGoal::Function { .. }));
    let (force_strict, caller_chain, flags) = match mode {
        ProgramMode::Eval(EvalGoal::Direct {
            strict,
            caller,
            flags,
        }) => (strict, Some(caller), flags),
        ProgramMode::Eval(_) => (false, None, Default::default()),
        ProgramMode::Script { force_strict } => (force_strict, None, Default::default()),
    };
    let new_target_allowed = flags.new_target_allowed;
    let super_call_allowed = flags.super_binding.allows_call();
    let source_text = program.source_text;
    let module = Rc::new(RefCell::new(ModuleBuilder::default()));
    let script_module_url = if matches!(mode, ProgramMode::Eval(EvalGoal::CommonJs))
        || module_specifier.starts_with("file://")
    {
        module_specifier.to_string()
    } else {
        Default::default()
    };
    // One walk of the unit gathers its capture facts and runs the
    // §12.9.3.1 + §15.7 strict-mode and §14.2.1 / §14.12.1 block-level
    // lexical early errors that oxc_parser does not flag on its own.
    let (unit_capture, mut early) = capture::CaptureFacts::of_checked_unit(
        program.body,
        strict_validation::EarlyErrors::new(
            program.directives,
            program.body,
            strict_validation::EarlyErrorContext {
                source_strict: force_strict || program.strict_directive,
                new_target_restriction: (!new_target_allowed)
                    .then_some(otter_syntax::SourceGoal::Script),
                super_property_allowed: flags.super_binding.allows_property(),
                super_call_allowed,
                private_names: Some(caller_private_names(caller_chain)),
                in_class_initializer: flags.in_class_field_initializer,
            },
        ),
    );
    early.strict_result()?;
    early.block_result()?;
    let main_is_async = unit_capture.top_level_await;
    let main_is_strict = force_strict || program.strict_directive;
    let var_depth = caller_chain.and_then(|chain| chain.var_depth);
    // §19.2.1.1 — a strict eval owns its variable environment; a sloppy
    // direct eval in a function extends the caller's; everything else
    // (scripts, sloppy global-level evals) declares on the global object.
    let function_var_env = eval_mode && !main_is_strict && var_depth.is_some();
    let global_var_bindings = !eval_mode || (!main_is_strict && var_depth.is_none());
    module.borrow_mut().push_function(Function {
        name: "<main>".into(),
        span: program.span,
        is_async: main_is_async,
        is_strict: main_is_strict,
        module_url: script_module_url.as_str().into(),
        ..Default::default()
    });
    let mut top = FunctionContext::new(Rc::clone(&module))
        .with_strict(main_is_strict)
        .with_module_url(script_module_url);
    // A nested closure or direct eval reaching a body binding keeps it in
    // a slot (every body binding when the body contains a direct eval).
    top.captured_names = unit_capture.captured(unit_capture.unit(), false);
    top.new_target_allowed = new_target_allowed;
    top.contains_direct_eval = unit_capture.unit_contains_eval();

    let mut top_level_vars: Vec<String> = Vec::new();
    hoist_var_names(program.body, &mut top_level_vars);
    // §19.2.1.3 step 3 — var/lexical conflicts against the caller chain.
    if !main_is_strict && let Some(chain) = caller_chain {
        if flags.forbid_var_arguments && top_level_vars.iter().any(|name| name == "arguments") {
            return Err(CompileError::Unsupported {
                node: "SyntaxError: eval body may not var-declare 'arguments' here".to_string(),
                span: program.span,
            });
        }
        check_eval_var_conflicts(chain, &top_level_vars, program.span)?;
    }

    // §19.2.1.1 — a nested direct eval inside this eval body inherits
    // the caller's `super` legality.
    top.super_binding = flags.super_binding;
    top.in_field_initializer = flags.in_class_field_initializer;
    if super_call_allowed {
        top.this_binding = crate::function_context::ThisBinding::Outer;
    }
    // A script `<main>` and an indirect eval run with no closure context.
    top.closure_context_empty = caller_chain.is_none();
    let mut cx = Compiler::new(top, unit_capture);
    cx.lazy_unit = lazy;
    cx.suppress_global_mirror = eval_mode && (main_is_strict || function_var_env);
    cx.in_eval = eval_mode;
    // §20.2.1.1 step 32 — the dynamic function's outer NFE gets no
    // self-name binding: `anonymous` inside the body resolves free.
    if function_constructor {
        cx.next_fn_expr_no_self_binding = true;
    }
    let scope_kind = if !eval_mode {
        otter_bytecode::ScopeKind::Block
    } else if main_is_strict {
        otter_bytecode::ScopeKind::EvalVar
    } else {
        otter_bytecode::ScopeKind::EvalLexical
    };
    cx.enter_scope_with_flags(
        scope_kind,
        otter_bytecode::ScopeFlags {
            strict: main_is_strict,
            var_scope: eval_mode && main_is_strict,
            has_extension: false,
        },
    );
    if let Some(chain) = caller_chain {
        inherit_caller_scopes(&mut cx, chain);
    }

    // §16.1.7 GlobalDeclarationInstantiation step 16 / §19.2.1.3
    // EvalDeclarationInstantiation step 16.a — script global code and
    // sloppy global-level eval code create their top-level `var` /
    // function bindings on the global object's environment record.
    // Script bindings are non-configurable; eval bindings are deletable.
    let program_span = program.span;
    let mut top_level_lex = Vec::new();
    hoist_lexical_names(program.body, &mut top_level_lex);
    if global_var_bindings {
        cx.script_global_vars = top_level_vars.iter().cloned().collect();
        // §16.1.7 steps 1–12 / §19.2.1.3 steps 5–11 — validate every
        // declared name before any binding is created so a failing
        // script instantiates nothing: lexicals first, then function
        // declarations, then plain vars.
        let function_names: HashSet<String> = top_level_hoistable_function_names(program.body)
            .into_iter()
            .collect();
        let mut seen: HashSet<&str> = HashSet::default();
        let mut validations: Vec<(&str, i32)> = Vec::new();
        if !eval_mode {
            for (name, _) in &top_level_lex {
                if seen.insert(name.as_str()) {
                    validations.push((name.as_str(), 0));
                }
            }
        }
        for name in &top_level_vars {
            if seen.insert(name.as_str()) {
                let kind = if function_names.contains(name.as_str()) {
                    2
                } else {
                    1
                };
                validations.push((name.as_str(), kind));
            }
        }
        for (name, kind) in validations {
            let name_idx = cx.intern_string_constant(name);
            cx.emit(
                Op::ValidateGlobalDecl,
                [Operand::ConstIndex(name_idx), Operand::Imm32(kind)],
                program_span,
            );
        }
    } else if function_var_env {
        // §19.2.1.3 steps 16–17 — a name the caller's variable scope does
        // not bind statically becomes a deletable binding of its eval
        // extension; a statically bound one is re-bound in place.
        let mut seen: HashSet<&str> = HashSet::default();
        for name in &top_level_vars {
            if seen.insert(name.as_str()) {
                eval_var_declaration_target(&mut cx, name, program_span);
            }
        }
    } else {
        pre_declare_var_bindings(&mut cx, &top_level_vars, program_span)?;
    }
    // §B.3.3.2/3 — sloppy script / eval bodies extend the variable
    // scope with block-level function declaration names.
    pre_declare_annex_b_functions(&mut cx, program.body, None, &top_level_lex, program_span)?;
    // §10.2.11 step 33 — pre-declare top-level `let` / `const` /
    // `class` names with TDZ. Script global code instead declares them
    // on the realm's global declarative record (§16.1.7 step 15); eval
    // lexicals stay private to the eval body (§19.2.1.1).
    if !eval_mode {
        cx.script_global_lexicals = top_level_lex.iter().map(|(name, _)| name.clone()).collect();
        let mut declared: HashSet<&str> = HashSet::default();
        for (name, is_const) in &top_level_lex {
            if !declared.insert(name.as_str()) {
                continue;
            }
            let name_idx = cx.intern_string_constant(name);
            cx.emit(
                Op::DeclareGlobalLex,
                [
                    Operand::ConstIndex(name_idx),
                    Operand::Imm32(i32::from(*is_const)),
                ],
                program_span,
            );
        }
    } else {
        pre_declare_lexical_bindings(&mut cx, &top_level_lex, program_span)?;
    }
    // §10.2.11 step 30 — top-level function declarations hoist so calls
    // before the source-level declaration resolve to the function value.
    hoist_function_declarations(&mut cx, program.body)?;
    if global_var_bindings {
        let function_names: HashSet<String> = top_level_hoistable_function_names(program.body)
            .into_iter()
            .collect();
        let mut declared: HashSet<&str> = HashSet::default();
        for name in &top_level_vars {
            if !declared.insert(name.as_str()) || function_names.contains(name.as_str()) {
                continue;
            }
            // §9.1.1.4.17 CreateGlobalVarBinding(name, configurable).
            let name_idx = cx.intern_string_constant(name);
            cx.emit(
                Op::DeclareGlobalVar,
                [
                    Operand::ConstIndex(name_idx),
                    Operand::Imm32(i32::from(eval_mode)),
                ],
                program_span,
            );
        }
    }

    // §8.4 — the program completion register (spec `V`).
    let completion_reg = cx.alloc_scratch();
    cx.emit(
        Op::LoadUndefined,
        [Operand::Register(completion_reg)],
        program_span,
    );
    cx.completion_reg = Some(completion_reg);
    // A directive prologue contributes its string values to the script /
    // `eval` completion value (so `eval('"x"')` evaluates to `"x"`).
    for directive in program.directives {
        let dst = cx.alloc_scratch();
        let const_idx = intern_js_string(&mut cx, directive.expression.value);
        cx.emit(
            Op::LoadString,
            [Operand::Register(dst), Operand::ConstIndex(const_idx)],
            (directive.span.start, directive.span.end),
        );
        cx.emit_completion_value(dst, (directive.span.start, directive.span.end));
    }
    for stmt in program.body {
        compile_discarded_statement(&mut cx, stmt)?;
    }
    cx.exit_scope();

    // The program completion value is whatever the completion
    // register holds when the body finishes.
    let span = program.span;
    cx.emit(Op::Return, [Operand::Register(completion_reg)], span);

    let lazy_environments = if cx.lazy_unit.is_some() && !cx.script_global_lexicals.is_empty() {
        let mut script_lexicals: Vec<String> = cx.script_global_lexicals.iter().cloned().collect();
        script_lexicals.sort();
        vec![otter_bytecode::LazyEnvironment {
            module_url: cx.module_url.clone(),
            script_lexicals,
            ..Default::default()
        }]
    } else {
        Vec::new()
    };
    let captures = Rc::clone(&cx.capture);
    cx.finish_entry("program")?;

    let kind = bytecode_source_kind(source_kind);

    let ModuleBuilder {
        functions,
        constants,
        template_sites,
        ..
    } = Rc::try_unwrap(module)
        .expect("module builder should be uniquely owned at finalize")
        .into_inner();

    let mut bytecode = BytecodeModule {
        module: module_specifier.to_string(),
        template_sites,
        source_kind: kind,
        functions,
        constants,
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments,
        function_source: None,
    };
    attach_source_text(&mut bytecode, source_text, program.linked_source, None);
    Ok((bytecode, captures))
}

/// Lower a parsed module using the same analysis that supplied the host's
/// requests. The host resolves URLs, the compiler emits edges in source
/// order and the linker only rebases the fragment.
///
/// # Errors
/// Returns a compile error for invalid or unsupported module syntax.
pub fn compile_module_program(
    program: &Program<'_>,
    source_kind: SyntaxSourceKind,
    mut analysis: ModuleAnalysis,
    host: ModuleHostInfo,
    options: CompileOptions,
) -> Result<CompiledModule, CompileError> {
    // One walk of the body gathers its capture facts and runs the
    // §12.9.3.1 + §15.7 strict-mode early errors (module bodies are always
    // strict mode code, §10.2.10) and the §14.2.1 / §14.12.1 block-level
    // lexical ones, with no Annex B exemption in strict code.
    let (unit_capture, mut early) = capture::CaptureFacts::of_checked_unit(
        &program.body,
        strict_validation::EarlyErrors::new(
            &program.directives,
            &program.body,
            strict_validation::EarlyErrorContext {
                source_strict: true,
                new_target_restriction: Some(otter_syntax::SourceGoal::Module),
                private_names: Some(crate::HashSet::default()),
                ..Default::default()
            },
        ),
    );
    early.strict_result()?;
    early.block_result()?;
    strict_validation::validate_module_early_errors(program)?;
    // §16.2.1 Static Semantics: Early Errors — `ImportDeclaration`
    // and `ExportDeclaration` are `ModuleItem` productions, not
    // statements; they may appear only directly under `ModuleBody`.
    // Nested occurrences (inside a `Block`, `IfStatement`, loop
    // body, etc.) are early `SyntaxError`s.
    // <https://tc39.es/ecma262/#sec-module-semantics-static-semantics-early-errors>
    validate_module_item_positions(program)?;
    let module = Rc::new(RefCell::new(ModuleBuilder::default()));
    let init_is_async = unit_capture.top_level_await;
    module.borrow_mut().push_function(Function {
        name: "<module-init>".into(),
        span: (program.span.start, program.span.end),
        is_module: true,
        is_async: init_is_async,
        is_strict: true,
        module_url: host.module_url.as_str().into(),
        // module_env, import_meta, link-phase flag (§16.2.1.7 — a
        // truthy third argument runs only the InitializeEnvironment
        // prologue and returns before the body).
        param_count: 3,
        ..Default::default()
    });

    let mut top = FunctionContext::new(Rc::clone(&module))
        .with_strict(true)
        .with_module_url(host.module_url.clone());
    top.captured_names = unit_capture.captured(unit_capture.unit(), false);
    // Hoisted function declarations instantiate during the link-phase
    // init invocation; the evaluation-phase invocation (a separate
    // frame over the same module context) must observe the same closure
    // values, so their bindings live in module-scope slots.
    for name in top_level_hoistable_function_names(&program.body) {
        top.captured_names.insert(name);
    }
    top.contains_direct_eval = unit_capture.unit_contains_eval();

    let mut edges = Vec::with_capacity(host.resolved_imports.len());
    for import in &mut analysis.imports {
        let request = ImportRequest::new(import.specifier.clone(), import.attr_type.clone());
        let Some(target) = host.resolved_imports.get(&request) else {
            continue;
        };
        import.target = Some(target.clone());
        edges.push(otter_bytecode::ModuleResolution {
            specifier: request.specifier,
            attr_type: request.attr_type,
            target: target.clone(),
            kind: import.kind.request_kind(),
        });
    }
    let mut state = ModuleState {
        pre_resolved_imports: host.resolved_imports,
        ..ModuleState::default()
    };
    // The metadata visitor has already validated the phase and extracted
    // the source names. Resolve each alias once for eager and lazy lowering.
    let mut imports = Vec::with_capacity(analysis.named_imports.len());
    for import in &analysis.named_imports {
        let request = ImportRequest::new(&import.specifier, import.attr_type.clone());
        let target = state
            .pre_resolved_imports
            .get(&request)
            .unwrap_or(&import.specifier)
            .clone();
        let binding = if import.is_namespace {
            ImportBinding::Namespace {
                target,
                deferred: import.is_deferred,
            }
        } else {
            ImportBinding::Named {
                target,
                name: import.name.clone(),
            }
        };
        imports.push((import.local.clone(), binding));
    }
    imports.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let environment = otter_bytecode::LazyEnvironment {
        module_url: host.module_url.clone(),
        imports,
        script_lexicals: Vec::new(),
    };
    // Only definitions in this module own slots. Forwarded names, including
    // imports exported under a local alias, belong to the linker.
    for export in &analysis.exports {
        if export.from.is_none()
            && let Some(local) = export.local.as_ref()
            && environment.import(local).is_none()
        {
            state.exported_names.insert(local.clone());
        }
    }
    top.module_state = Some(state);

    let mut cx = Compiler::new(top, unit_capture);
    cx.environment = Some(&environment);
    cx.resolutions = &edges;
    cx.lazy_unit = lazy_unit(options, source_kind, true);
    // The module scope's context (descriptor 0) is allocated by the runtime
    // once per module and handed to both `<module-init>` invocations (link
    // and evaluation) as their closure context.
    cx.enter_scope_with_flags(
        otter_bytecode::ScopeKind::Module,
        otter_bytecode::ScopeFlags {
            strict: true,
            var_scope: true,
            has_extension: false,
        },
    );
    cx.install_runtime_created_scope();
    let span0 = (program.span.start, program.span.end);
    // Only the environment and import.meta are shared with nested functions.
    let env_storage = cx.declare_forced_slot(
        crate::compiler::MODULE_ENV_BINDING,
        otter_bytecode::SlotKind::ModuleEnv,
        span0,
    )?;
    cx.mark_initialized(crate::compiler::MODULE_ENV_BINDING);
    let meta_storage = cx.declare_forced_slot(
        crate::compiler::IMPORT_META_BINDING,
        otter_bytecode::SlotKind::ImportMeta,
        span0,
    )?;
    cx.mark_initialized(crate::compiler::IMPORT_META_BINDING);
    // Params: r0 = module_env, r1 = import_meta, r2 = link-phase flag.
    // Evaluation uses the same closure context and skips all initialization.
    cx.scratch = 3;
    let eval_phase_jump = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(2), span0);
    cx.emit_store_storage(0, env_storage, span0);
    cx.emit_store_storage(1, meta_storage, span0);

    // §16.2.1.7. Before lexical and function declarations, the only
    // source bindings in this scope are the hoisted vars.
    let mut module_vars = Vec::new();
    hoist_var_names(&program.body, &mut module_vars);
    pre_declare_var_bindings(&mut cx, &module_vars, span0)?;
    let mut module_lex: Vec<(String, bool)> = Vec::new();
    hoist_lexical_names(&program.body, &mut module_lex);
    pre_declare_lexical_bindings(&mut cx, &module_lex, span0)?;
    // §10.2.11 step 30 — top-level function declarations hoist to
    // the module scope so cross-references work regardless of
    // source order.
    hoist_function_declarations(&mut cx, &program.body)?;
    // Link phase ends here — the body belongs to evaluation.
    cx.emit(Op::ReturnUndefined, [], span0);
    cx.patch_branch_to_here(eval_phase_jump);

    for stmt in &program.body {
        compile_discarded_statement(&mut cx, stmt)?;
    }
    cx.exit_scope();

    cx.emit(Op::ReturnUndefined, [], span0);

    let lazy = cx.lazy_unit.is_some();
    cx.finish_entry("module")?;
    let module_resolutions = if edges.is_empty() {
        Vec::new()
    } else {
        vec![otter_bytecode::ModuleRequests {
            referrer: host.module_url.clone(),
            edges,
        }]
    };
    let lazy_environments = if lazy && !environment.imports.is_empty() {
        vec![environment]
    } else {
        Vec::new()
    };

    let kind = bytecode_source_kind(source_kind);

    let ModuleBuilder {
        functions,
        constants,
        template_sites,
        ..
    } = Rc::try_unwrap(module)
        .expect("module builder should be uniquely owned at finalize")
        .into_inner();

    let mut bytecode = BytecodeModule {
        module: host.module_url.clone(),
        template_sites,
        source_kind: kind,
        functions,
        constants,
        module_resolutions,
        module_inits: Vec::new(),
        lazy_environments,
        function_source: None,
    };
    attach_source_text(&mut bytecode, program.source_text, false, None);
    let mut metadata = CompiledModuleMetadata::span_only_from_bytecode_with_source(
        &bytecode,
        &host.module_url,
        kind,
    )?;
    metadata.imports = analysis.imports;
    metadata.exports = analysis.exports;
    metadata.named_imports = analysis.named_imports;
    Ok(CompiledModule::new(bytecode, metadata))
}

/// Names of top-level hoistable function declarations — plain
/// declarations, `export function`, and named `export default
/// function`. §16.2.1.7 InitializeEnvironment instantiates these
/// during the link phase.
fn top_level_hoistable_function_names(stmts: &[Statement<'_>]) -> Vec<String> {
    let mut out = Vec::new();
    for stmt in stmts {
        let f = match stmt {
            Statement::FunctionDeclaration(f) if !f.declare => Some(&**f),
            Statement::ExportDeclaration(decl) => {
                if let oxc_ast::ast::Declaration::FunctionDeclaration(f) = &decl.declaration
                    && !f.declare
                {
                    Some(&**f)
                } else {
                    None
                }
            }
            Statement::ExportDefaultDeclaration(decl) => {
                if let oxc_ast::ast::ExportDefaultDeclarationKind::FunctionDeclaration(f) =
                    &decl.declaration
                    && !f.declare
                {
                    Some(&**f)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(f) = f
            && let Some(id) = &f.id
        {
            out.push(id.name.as_str().to_string());
        }
    }
    out
}

/// §16.2.1 — reject `ImportDeclaration` / `ExportDeclaration` in any
/// position other than directly under `ModuleBody`. Top-level
/// occurrences are kept; nested ones (inside a `Block`, `IfStatement`,
/// loop body, switch case, labeled statement, try/catch/finally,
/// function or class body, …) produce a `SyntaxError`.
///
/// # See also
/// - <https://tc39.es/ecma262/#prod-ModuleItem>
/// - <https://tc39.es/ecma262/#sec-module-semantics-static-semantics-early-errors>
fn validate_module_item_positions(program: &Program<'_>) -> Result<(), CompileError> {
    use oxc_ast_visit::Visit;

    struct ModuleItemFinder {
        found: Option<(u32, u32, &'static str)>,
    }
    impl<'a> Visit<'a> for ModuleItemFinder {
        fn visit_import_declaration(&mut self, it: &oxc_ast::ast::ImportDeclaration<'a>) {
            if self.found.is_none() {
                self.found = Some((it.span.start, it.span.end, "import"));
            }
        }
        fn visit_export_named_declaration(
            &mut self,
            it: &oxc_ast::ast::ExportNamedDeclaration<'a>,
        ) {
            if self.found.is_none() {
                self.found = Some((it.span.start, it.span.end, "export"));
            }
        }
        fn visit_export_declaration(&mut self, it: &oxc_ast::ast::ExportDeclaration<'a>) {
            if self.found.is_none() {
                self.found = Some((it.span.start, it.span.end, "export"));
            }
        }
        fn visit_export_from_declaration(&mut self, it: &oxc_ast::ast::ExportFromDeclaration<'a>) {
            if self.found.is_none() {
                self.found = Some((it.span.start, it.span.end, "export"));
            }
        }
        fn visit_export_default_declaration(
            &mut self,
            it: &oxc_ast::ast::ExportDefaultDeclaration<'a>,
        ) {
            if self.found.is_none() {
                self.found = Some((it.span.start, it.span.end, "export"));
            }
        }
        fn visit_export_all_declaration(&mut self, it: &oxc_ast::ast::ExportAllDeclaration<'a>) {
            if self.found.is_none() {
                self.found = Some((it.span.start, it.span.end, "export"));
            }
        }
    }

    for stmt in &program.body {
        if matches!(
            stmt,
            Statement::ImportDeclaration(_)
                | Statement::ExportDeclaration(_)
                | Statement::ExportNamedDeclaration(_)
                | Statement::ExportFromDeclaration(_)
                | Statement::ExportDefaultDeclaration(_)
                | Statement::ExportAllDeclaration(_)
        ) {
            continue;
        }
        let mut finder = ModuleItemFinder { found: None };
        finder.visit_statement(stmt);
        if let Some((_, _, kind)) = finder.found {
            return Err(CompileError::Syntax {
                messages: vec![format!(
                    "SyntaxError: `{kind}` declarations may only appear at the top level of a module"
                )],
                diagnostics: Vec::new(),
            });
        }
    }
    Ok(())
}
