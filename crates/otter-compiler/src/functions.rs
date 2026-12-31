//! Function, arrow, and callable lowering.
//!
//! One lowering serves ordinary functions, methods, class constructors, and
//! arrows. A function's scopes follow FunctionDeclarationInstantiation
//! (§10.2.11), outermost first:
//!
//! - `FunctionName` — a named function expression's immutable self binding,
//!   initialized from `LoadSelf`;
//! - `Callee` — only for a sloppy function whose parameter list has
//!   expressions and a direct eval: the extension anchor for that eval's
//!   `var`s, outside the parameters;
//! - `Params` — formals and `arguments` when the parameter list has
//!   expressions (their slots start in the TDZ);
//! - `Body` — the VariableEnvironment: `var`s, functions, and top-level
//!   lexicals; with a simple parameter list the formals live here too. A
//!   sloppy function whose own code calls eval anchors the extension here.
//!
//! Each scope gets a context only when it owns a slot or anchors an
//! extension. A derived constructor whose `this` an arrow, an arrow
//! `super()`, or a direct eval observes keeps `this` in a `DerivedThis` slot
//! of its first own scope.
//!
//! # Contents
//! - [`compile_function_full`] / [`compile_arrow_function`] — lower one
//!   function into the module's function table.
//! - [`compile_function_impl`] — the shared lowering, with optional class
//!   instance-field injection for constructors.
//! - [`ClosureRecord`] / [`emit_make_callable`] — materialize the callable
//!   over the creator's innermost context.
//! - [`Compiler::finish_body`] publishes the frame in its reserved record.
//!
//! # Invariants
//! - Nested functions are registered in the shared module builder.
//! - Every `CreateContext` of the prologue precedes `GeneratorStart`.
//! - A closure captures exactly the context that was innermost when its
//!   body was compiled, which is the chain its static depths assume.
//! - Concise arrows and direct return statements share expression lowering.
//! - An implicit undefined return is omitted when the final source statement
//!   already returns, so the authoritative CFG contains no dead tail block.
//!
//! # See also
//! - `params` and `function_context`

use crate::function_context::ThisBinding;
use crate::scope::CtxReg;
use crate::*;
use otter_bytecode::{ScopeFlags, ScopeKind, SlotKind, SuperBinding};

/// A compiled function plus the context its closure must capture.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClosureRecord {
    pub(crate) function_id: u32,
    /// The creator's innermost context when the body was compiled.
    pub(crate) ctx: CtxReg,
    /// The body reads its closure context.
    pub(crate) needs_context: bool,
    pub(crate) is_arrow: bool,
}

/// Instance initialization is local to the constructor being compiled.
/// A brand can exist even when the class has no fields.
pub(crate) struct FieldInjection<'r, 'a> {
    pub(crate) fields: &'r [&'r oxc_ast::ast::PropertyDefinition<'a>],
    pub(crate) is_derived: bool,
    pub(crate) brand: Option<crate::compiler::ScopeLocation>,
    pub(crate) contains_eval: bool,
}

impl FieldInjection<'_, '_> {
    pub(crate) fn super_binding(&self) -> SuperBinding {
        if self.is_derived {
            SuperBinding::Derived
        } else {
            SuperBinding::Instance
        }
    }
}

/// Everything [`compile_function_impl`] needs about one function.
pub(crate) struct FunctionSpec<'r, 'a> {
    pub(crate) name: &'r str,
    pub(crate) params: &'r oxc_ast::ast::FormalParameters<'a>,
    pub(crate) body: Option<crate::body::Body<'r, 'a>>,
    pub(crate) span: (u32, u32),
    pub(crate) is_async: bool,
    pub(crate) is_generator: bool,
    pub(crate) force_strict: bool,
    pub(crate) is_arrow: bool,
    /// Named function expression: bind the self name (§15.2.5 funcEnv).
    pub(crate) nfe_self: bool,
    /// Present for every class constructor, even one without fields.
    pub(crate) constructor: Option<FieldInjection<'r, 'a>>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_function_full(
    parent: &mut Compiler,
    name: &str,
    params: &oxc_ast::ast::FormalParameters<'_>,
    body: &Option<oxc_allocator::Box<'_, oxc_ast::ast::FunctionBody<'_>>>,
    span: (u32, u32),
    is_async: bool,
    is_generator: bool,
    force_strict: bool,
) -> Result<ClosureRecord, CompileError> {
    compile_function_impl(
        parent,
        FunctionSpec {
            name,
            params,
            body: body.as_deref().map(crate::body::Body::Block),
            span,
            is_async,
            is_generator,
            force_strict,
            is_arrow: false,
            nfe_self: false,
            constructor: None,
        },
    )
}

/// Compile a named function expression, binding its self name.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_named_function_expression(
    parent: &mut Compiler,
    name: &str,
    params: &oxc_ast::ast::FormalParameters<'_>,
    body: &Option<oxc_allocator::Box<'_, oxc_ast::ast::FunctionBody<'_>>>,
    span: (u32, u32),
    is_async: bool,
    is_generator: bool,
) -> Result<ClosureRecord, CompileError> {
    compile_function_impl(
        parent,
        FunctionSpec {
            name,
            params,
            body: body.as_deref().map(crate::body::Body::Block),
            span,
            is_async,
            is_generator,
            force_strict: false,
            is_arrow: false,
            nfe_self: true,
            constructor: None,
        },
    )
}

/// Compile an arrow function. `() => expr` lowers to one
/// `Return(expr)`; a block body lowers like any function body.
pub(crate) fn compile_arrow_function(
    parent: &mut Compiler,
    arrow: &oxc_ast::ast::ArrowFunctionExpression<'_>,
    inferred_name: Option<&str>,
    span: (u32, u32),
) -> Result<ClosureRecord, CompileError> {
    compile_function_impl(
        parent,
        FunctionSpec {
            name: inferred_name.unwrap_or("<arrow>"),
            params: &arrow.params,
            body: Some(crate::body::Body::Arrow(&arrow.body)),
            span,
            is_async: arrow.r#async,
            is_generator: false,
            force_strict: false,
            is_arrow: true,
            nfe_self: false,
            constructor: None,
        },
    )
}

pub(crate) fn compile_function_impl(
    parent: &mut Compiler,
    spec: FunctionSpec<'_, '_>,
) -> Result<ClosureRecord, CompileError> {
    let FunctionSpec {
        name,
        params,
        body,
        span,
        is_async,
        is_generator,
        force_strict,
        is_arrow,
        nfe_self,
        constructor,
    } = spec;
    let is_async_generator = is_async && is_generator;
    let method_home = std::mem::take(&mut parent.next_method_home);
    let is_method = method_home.allows_property();
    let class_ctor = constructor.is_some();
    let super_binding = if let Some(ctor) = &constructor {
        ctor.super_binding()
    } else if is_arrow {
        parent.super_binding
    } else {
        method_home
    };
    let derived_ctor = class_ctor && super_binding.allows_call();
    let source_text_span = std::mem::take(&mut parent.next_fn_source_text_span);
    let lazy_method = std::mem::take(&mut parent.next_fn_lazy_method);
    let eager = parent.capture.eager_functions.contains(&span.0);
    let declaration = std::mem::take(&mut parent.next_fn_declaration);
    let module = Rc::clone(&parent.top_mut().module);
    let body_has_strict_directive = body.is_some_and(|b| b.has_use_strict_directive());
    let function_is_strict = force_strict || parent.is_strict || body_has_strict_directive;
    // A body that may wait for its first call: the unit compiles lazily, the
    // function is not run as soon as it is created, and nothing about it
    // needs the creating frame (constructors and their field initializers).
    let top_level_eager = parent
        .lazy_unit
        .is_some_and(|unit| unit.top_level_eager && parent.stack.len() == 1);
    // A function this body compile left unparsed has only its recorded
    // facts here: it compiles lazily whatever the heuristics would choose.
    let skipped = parent
        .skips
        .as_ref()
        .is_some_and(|skips| skips.contains(span.0));
    let lazy_form = match parent.lazy_unit {
        Some(_) if (skipped || (!eager && !top_level_eager)) && body.is_some() && !class_ctor => {
            if is_arrow {
                let (enclosing_async, enclosing_generator) = parent.enclosing_function_kind();
                Some((
                    otter_bytecode::LazyForm::Arrow {
                        enclosing_async,
                        enclosing_generator,
                        new_target_allowed: parent.new_target_allowed,
                        in_field_initializer: parent.in_field_initializer,
                    },
                    span,
                ))
            } else if is_method {
                lazy_method
            } else if declaration {
                Some((otter_bytecode::LazyForm::FunctionDeclaration, span))
            } else {
                Some((otter_bytecode::LazyForm::Function, span))
            }
        }
        _ => None,
    };
    if skipped && lazy_form.is_none() {
        return Err(CompileError::Unsupported {
            node: "internal: a skipped function body cannot compile lazily".to_string(),
            span,
        });
    }
    // Methods and arrows require unique parameter names even in sloppy code.
    let formals = Formals::analyze(params, function_is_strict, is_method || is_arrow, span)?;
    if let (Some((form, range)), Some(unit)) = (lazy_form, parent.lazy_unit) {
        let preparse = match &parent.skips {
            Some(skips) if skipped => crate::preparse::of_skipped(skips, span.0),
            skips => crate::preparse::collect(&parent.capture, skips.as_deref(), span.0),
        };
        let lazy = otter_bytecode::LazyFunction {
            range,
            form,
            outer_strict: parent.is_strict,
            super_binding,
            self_binding: nfe_self,
            module_goal: unit.module_goal,
            typescript: unit.typescript,
            jsx: unit.jsx,
        };
        return Ok(push_lazy_function(
            parent,
            LazyRecord {
                name,
                span,
                source_text_span,
                is_strict: function_is_strict,
                params,
                length: formals.length,
                is_async,
                is_generator,
                is_method,
                is_arrow,
                lazy,
                preparse,
            },
        ));
    }
    let fields = constructor.filter(|ctor| !ctor.fields.is_empty() || ctor.brand.is_some());
    let fields_contain_eval = fields
        .as_ref()
        .is_some_and(|injection| injection.contains_eval);
    // Any direct eval inside (nested functions included) can read every
    // binding it can see, so every own binding becomes a slot.
    let unit = Rc::clone(&parent.capture);
    let facts = body.map(|b| unit.function(b));
    let contains_direct_eval =
        facts.is_some_and(|facts| unit.contains_eval(facts)) || fields_contain_eval;
    // A sloppy direct eval in the function's OWN code creates `var`s in the
    // variable environment: that scope anchors the eval extension.
    let params_eval = formals.has_expressions
        && !function_is_strict
        && facts.is_some_and(capture::ScopeFacts::params_eval);
    let body_eval = !function_is_strict && facts.is_some_and(capture::ScopeFacts::body_eval);
    let legacy_arguments_observable = !is_arrow
        && !function_is_strict
        && !is_method
        && !is_async
        && !is_generator
        && facts.is_some_and(capture::ScopeFacts::reads_dot_arguments);
    // Reuse the same declarations for instantiation, Annex B and conflicts.
    let mut lexical_names = Vec::new();
    if let Some(body) = body {
        hoist_lexical_names(body.statements(), &mut lexical_names);
    }
    let lexical_arguments =
        !formals.has_expressions && lexical_names.iter().any(|(name, _)| name == "arguments");
    let body_needs_arguments_object = !is_arrow
        && !lexical_arguments
        && (facts.is_some_and(capture::ScopeFacts::uses_arguments) || contains_direct_eval);
    let needs_arguments = body_needs_arguments_object || legacy_arguments_observable;
    let uses_mapped_arguments =
        body_needs_arguments_object && !function_is_strict && formals.simple;
    // A mapped object aliases the formals only where the aliasing can be
    // observed: the object escapes or is written, a formal is assigned, or a
    // direct eval can reach either. Otherwise its elements always equal the
    // formals and the formals stay plain. A legacy `f.arguments` read builds
    // a separate object from the activation's actual arguments, so it
    // observes no alias.
    let aliased_formals = uses_mapped_arguments
        && (contains_direct_eval
            || facts.is_none_or(|facts| {
                facts.arguments_escapes()
                    || formals.names.iter().any(|name| unit.assigned(facts, name))
            }));
    let arguments_forward_only = body_needs_arguments_object
        && !contains_direct_eval
        && facts.is_some_and(capture::ScopeFacts::arguments_forward_only);
    let derived_this = derived_ctor && facts.is_some_and(capture::ScopeFacts::captures_this);

    let mut child = FunctionContext::new(Rc::clone(&module))
        .with_strict(function_is_strict)
        .with_module_url(parent.module_url.clone());
    child.super_binding = super_binding;
    if is_arrow {
        child = child.with_arrow();
        if parent.this_binding != ThisBinding::Frame {
            child.this_binding = ThisBinding::Outer;
        }
        child.in_field_initializer = parent.in_field_initializer;
        child.binds_arguments = formals.contains("arguments");
    } else {
        // §10.2.11 — every non-arrow function's variable environment
        // binds `arguments`.
        child.binds_arguments = true;
    }
    child.new_target_allowed = !is_arrow || parent.new_target_allowed;
    child.is_async_generator = is_async_generator;
    child.is_async = is_async;
    child.is_generator = is_generator;
    child.proper_tail_calls = !is_async && !is_generator && !class_ctor;
    let mut self_name_referenced = false;
    if let Some(facts) = facts {
        child.captured_names = unit.captured(facts, true);
        if is_arrow {
            child.captured_names.remove("arguments");
        }
        let self_name_in_inner = contains_direct_eval || unit.inner_references(facts, name);
        self_name_referenced = contains_direct_eval || unit.references(facts, name);
        if nfe_self && self_name_in_inner {
            child.captured_names.insert(name.to_string());
        }
        // A nested closure referencing `arguments` (in a parameter default
        // or the body) reads the object through a slot.
        if body_needs_arguments_object && unit.inner_references(facts, "arguments") {
            child.captured_names.insert("arguments".to_string());
        }
        if contains_direct_eval {
            child.captured_names.extend(unit.own_names(facts, true));
            if is_arrow {
                child.captured_names.remove("arguments");
                if child.binds_arguments {
                    child.captured_names.insert("arguments".to_string());
                }
            }
        }
    }
    if fields_contain_eval {
        child.captured_names.insert("arguments".to_string());
    }
    child.contains_direct_eval = contains_direct_eval;
    child.arguments_forward_only = arguments_forward_only;
    if aliased_formals {
        child
            .mapped_argument_names
            .extend(formals.names.iter().map(|&name| name.to_owned()));
    }

    let parent_ctx = parent.innermost_ctx();
    child.closure_context_empty = parent_ctx == CtxReg::Closure && parent.closure_context_empty;
    parent.push(child);
    let param_count = u16::try_from(params.items.len()).expect("too many parameters");
    let length = formals.length;
    parent.scratch = param_count;
    let has_rest = params.rest.is_some();

    let function_id = module.borrow_mut().push_function(Function {
        name: name.into(),
        span,
        source_text_span,
        is_strict: function_is_strict,
        param_count,
        length,
        has_rest,
        is_async,
        is_generator,
        is_async_generator,
        is_method,
        is_arrow,
        is_derived_constructor: derived_ctor,
        needs_arguments,
        asm_module: body.and_then(crate::body::Body::block).is_some_and(|body| {
            body.directives
                .iter()
                .any(|directive| directive.directive.as_str() == "use asm")
        }),
        arguments_object_kind: if uses_mapped_arguments {
            ArgumentsObjectKind::Mapped
        } else {
            ArgumentsObjectKind::Unmapped
        },
        module_url: parent.module_url.as_str().into(),
        ..Default::default()
    });

    let result = compile_function_scopes(
        parent,
        FunctionScopes {
            name,
            params,
            body,
            span,
            is_generator,
            function_is_strict,
            self_binding: nfe_self
                && self_name_referenced
                && !name.is_empty()
                && !formals.contains(name),
            formals,
            lexical_names,
            params_eval,
            body_eval,
            derived_this,
            body_needs_arguments_object,
            aliased_formals,
            fields,
        },
    );
    let mut child = parent.pop();
    let argument_source = result?;
    // The escape proof follows copies and exception edges. Indexed reads
    // must retain the live context of any parameter alias they can observe.
    if body_needs_arguments_object
        && !arguments_forward_only
        && let Some(source) = argument_source
        && !contains_direct_eval
        && !is_async
        && !is_generator
        && !is_async_generator
        && let Some(plan) = crate::arguments_elision::analyze(
            &child.code,
            &module.borrow().constants,
            child.scratch_window(),
            &child.closure_ctx_patches,
            &child.handlers,
        )
    {
        crate::arguments_elision::lower(&mut child, plan, source);
    }
    let needs_context = parent.finish_body(child, function_id, "function")?;
    Ok(ClosureRecord {
        function_id,
        ctx: parent_ctx,
        needs_context,
        is_arrow,
    })
}

/// The call-visible shape of a function whose body compiles on first call.
struct LazyRecord<'r, 'a> {
    name: &'r str,
    span: (u32, u32),
    source_text_span: Option<(u32, u32)>,
    is_strict: bool,
    length: u16,
    params: &'r oxc_ast::ast::FormalParameters<'a>,
    is_async: bool,
    is_generator: bool,
    is_method: bool,
    is_arrow: bool,
    lazy: otter_bytecode::LazyFunction,
    preparse: Option<Box<otter_bytecode::Preparse>>,
}

/// Register a lazily compiled function: its call-visible shape and a
/// placeholder body the first call replaces. Its closure captures the
/// creator's innermost context whatever the body turns out to read.
fn push_lazy_function(parent: &mut Compiler, record: LazyRecord<'_, '_>) -> ClosureRecord {
    let module = Rc::clone(&parent.top_mut().module);
    let mut code = FunctionCodeBuilder::new();
    code.push(Op::ReturnUndefined, &[]);
    let finished = code.finish();
    let spans = [SpanEntry {
        pc: 0,
        span: record.span,
    }];
    let function_id = module.borrow_mut().push_function(Function {
        name: record.name.into(),
        span: record.span,
        source_text_span: record.source_text_span,
        is_strict: record.is_strict,
        module_url: parent.module_url.as_str().into(),
        param_count: u16::try_from(record.params.items.len()).expect("too many parameters"),
        length: record.length,
        has_rest: record.params.rest.is_some(),
        is_async: record.is_async,
        is_generator: record.is_generator,
        is_async_generator: record.is_async && record.is_generator,
        is_method: record.is_method,
        is_arrow: record.is_arrow,
        // The placeholder only returns undefined. The compiled body
        // publishes its own receiver requirement when installed.
        ignores_this: true,
        lazy: Some(record.lazy),
        preparse: record.preparse,
        code: finished,
        spans: otter_bytecode::SpanTable::new(&spans),
        ..Default::default()
    });
    ClosureRecord {
        function_id,
        ctx: parent.innermost_ctx(),
        needs_context: true,
        is_arrow: record.is_arrow,
    }
}

struct FunctionScopes<'r, 'a> {
    name: &'r str,
    params: &'r oxc_ast::ast::FormalParameters<'a>,
    body: Option<crate::body::Body<'r, 'a>>,
    span: (u32, u32),
    is_generator: bool,
    function_is_strict: bool,
    self_binding: bool,
    formals: Formals<'r>,
    lexical_names: Vec<(String, bool)>,
    params_eval: bool,
    body_eval: bool,
    derived_this: bool,
    body_needs_arguments_object: bool,
    aliased_formals: bool,
    fields: Option<FieldInjection<'r, 'a>>,
}

/// Lower the function's scopes and body into the frame on top of the
/// stack. Parameter emission also determines eligibility for scalar reads.
fn compile_function_scopes(
    parent: &mut Compiler,
    f: FunctionScopes<'_, '_>,
) -> Result<Option<otter_bytecode::ArgumentReadSource>, CompileError> {
    let span = f.span;
    let strict = f.function_is_strict;
    // §15.2.5 — a named function expression's funcEnv holds its own name,
    // outside every other scope of the function.
    if f.self_binding {
        parent.enter_scope_with_flags(
            ScopeKind::FunctionName,
            ScopeFlags {
                strict,
                var_scope: false,
                has_extension: false,
            },
        );
        let storage = parent.declare_binding(f.name, SlotKind::FnSelfName, span)?;
        parent.mark_fn_self_name(f.name);
        match storage {
            BindingStorage::Register { reg } => {
                parent.emit(Op::LoadSelf, [Operand::Register(reg)], span);
            }
            BindingStorage::Slot { .. } => {
                let tmp = parent.alloc_scratch();
                parent.emit(Op::LoadSelf, [Operand::Register(tmp)], span);
                parent.emit_store_storage(tmp, storage, span);
            }
        }
        parent.mark_initialized(f.name);
    }
    // §10.2.11 step 20 — a sloppy parameter list with expressions keeps a
    // separate callee environment that receives a parameter eval's `var`s.
    if f.params_eval {
        parent.enter_scope_with_flags(
            ScopeKind::Callee,
            ScopeFlags {
                strict: false,
                var_scope: true,
                has_extension: true,
            },
        );
        parent.ensure_innermost_context(span)?;
    }
    let param_scope_kind = if f.formals.has_expressions {
        ScopeKind::Params
    } else {
        ScopeKind::Body
    };
    let simple_body_extension = !f.formals.has_expressions && f.body_eval;
    parent.enter_scope_with_flags(
        param_scope_kind,
        ScopeFlags {
            strict,
            var_scope: !f.formals.has_expressions,
            has_extension: simple_body_extension,
        },
    );
    let param_scope = parent.scopes.len() - 1;
    parent.top_mut().var_scope = param_scope;
    if simple_body_extension {
        parent.ensure_innermost_context(span)?;
    }
    if f.derived_this {
        let storage = parent.declare_forced_slot("this", SlotKind::DerivedThis, span)?;
        let BindingStorage::Slot {
            ctx: CtxReg::Reg(ctx),
            slot,
        } = storage
        else {
            unreachable!("a function's own scope context is a register");
        };
        parent.mark_initialized("this");
        parent.this_binding = ThisBinding::Own { ctx, slot };
    }
    // §15.7.10 — a base class runs field initializers from [[Construct]]
    // before the constructor binds its parameters: they never observe the
    // constructor's parameter bindings.
    if let Some(injection) = &f.fields
        && !injection.is_derived
    {
        crate::class::emit_instance_field_inits(parent, injection)?;
    }

    f.formals.declare(parent, span)?;
    // §10.2.11 step 22 — bind `arguments` BEFORE the formals are
    // initialized, so a parameter default can read it.
    if f.body_needs_arguments_object
        && !parent.arguments_forward_only
        && parent.lookup_in_current_scope("arguments").is_none()
    {
        let storage = parent.declare_binding("arguments", SlotKind::Arguments, span)?;
        let tmp = parent.alloc_scratch();
        let ctx_operand = match parent.scopes[param_scope].context.map(|ctx| ctx.reg) {
            Some(CtxReg::Reg(reg)) if f.aliased_formals => reg,
            _ => tmp,
        };
        parent.emit(
            Op::CollectArguments,
            [Operand::Register(tmp), Operand::Register(ctx_operand)],
            span,
        );
        parent.emit_store_storage(tmp, storage, span);
        parent.mark_initialized("arguments");
    }
    parent.in_param_init = true;
    let argument_source = f
        .formals
        .initialize(parent, f.params, f.aliased_formals, span)?;
    parent.in_param_init = false;
    crate::type_hints::annotate_formal_parameters(parent, f.params);
    if let Some(expression) = f.body.and_then(crate::body::Body::expression) {
        let inner_span = {
            let span = oxc_span::GetSpan::span(expression);
            (span.start, span.end)
        };
        crate::statements::compile_direct_return(parent, expression, inner_span)?;
        return Ok(argument_source);
    }

    // §10.2.11 step 28 — with parameter expressions the body owns a
    // separate variable environment.
    if f.formals.has_expressions {
        parent.enter_scope_with_flags(
            ScopeKind::Body,
            ScopeFlags {
                strict,
                var_scope: true,
                has_extension: f.body_eval,
            },
        );
        let body_scope = parent.scopes.len() - 1;
        parent.top_mut().var_scope = body_scope;
        if f.body_eval {
            parent.ensure_innermost_context(span)?;
        }
    }
    let mut ends_with_return = false;
    // A concise arrow body returned above: what is left is a block.
    if let Some(body) = f.body.and_then(crate::body::Body::block) {
        let mut var_names: Vec<String> = Vec::new();
        hoist_var_names(&body.statements, &mut var_names);
        pre_declare_annex_b_functions(
            parent,
            &body.statements,
            Some(&f.formals.names),
            &f.lexical_names,
            span,
        )?;
        pre_declare_var_bindings(parent, &var_names, span)?;
        // §10.2.11 step 28.f — with parameter expressions, a body `var`
        // naming a parameter-environment binding starts with that
        // binding's current value.
        if f.formals.has_expressions {
            let mut seen: crate::HashSet<&str> = crate::HashSet::default();
            for name in &var_names {
                if !seen.insert(name.as_str()) {
                    continue;
                }
                let Some(param_info) = parent.scopes[param_scope].bindings.get(name).copied()
                else {
                    continue;
                };
                let Some(body_info) = parent.lookup_in_current_scope(name) else {
                    continue;
                };
                let tmp = parent.alloc_scratch();
                parent.emit_load_storage(tmp, param_info.storage, span);
                parent.emit_store_storage(tmp, body_info.storage, span);
            }
        }
        let lex_names = f.lexical_names;
        validate_no_param_lexical_conflict(&f.formals, &lex_names, span)?;
        pre_declare_lexical_bindings(parent, &lex_names, span)?;
        hoist_function_declarations(parent, &body.statements)?;
        if f.is_generator {
            parent.emit(Op::GeneratorStart, [], span);
        }
        let derived_fields = f.fields.as_ref().filter(|injection| injection.is_derived);
        let mut fields_emitted = derived_fields.is_none();
        for stmt in &body.statements {
            // `super(), this.#x = …` — the shape minifiers join a
            // constructor's statements into. The fields are initialized as
            // the `super(...)` returns (§13.3.7.1 step 11), before the rest
            // of the sequence touches them.
            if !fields_emitted
                && let Some((call, rest)) = crate::class::leading_super_call_in_sequence(stmt)
            {
                let mark = parent.scratch;
                crate::expr::compile_expr(parent, call, {
                    let s = oxc_span::GetSpan::span(call);
                    (s.start, s.end)
                })?;
                parent.scratch = mark;
                crate::class::emit_instance_field_inits(
                    parent,
                    derived_fields.expect("derived field injection"),
                )?;
                fields_emitted = true;
                for expr in rest {
                    let mark = parent.scratch;
                    crate::expr::compile_expr(parent, expr, {
                        let s = oxc_span::GetSpan::span(expr);
                        (s.start, s.end)
                    })?;
                    parent.scratch = mark;
                }
                continue;
            }
            compile_discarded_statement(parent, stmt)?;
            // Derived classes initialize fields once the constructor's
            // statement-level `super(...)` returns.
            if !fields_emitted && crate::class::is_top_level_super_call(stmt) {
                crate::class::emit_instance_field_inits(
                    parent,
                    derived_fields.expect("derived field injection"),
                )?;
                fields_emitted = true;
            }
        }
        if !fields_emitted {
            crate::class::emit_instance_field_inits(
                parent,
                derived_fields.expect("derived field injection"),
            )?;
        }
        ends_with_return = matches!(body.statements.last(), Some(Statement::ReturnStatement(_)));
    } else if let Some(injection) = &f.fields
        && injection.is_derived
    {
        crate::class::emit_instance_field_inits(parent, injection)?;
    }
    if !ends_with_return {
        parent.emit(Op::ReturnUndefined, [], span);
    }
    Ok(argument_source)
}

/// Materialize a callable for `record` into `dst`: a closure over the
/// creator's context when the body reads it, a context-free function
/// otherwise. Arrows always go through `MakeClosure` so the VM snapshots
/// the creator's `this` / `new.target`.
pub(crate) fn emit_make_callable(
    cx: &mut Compiler,
    dst: u16,
    record: &ClosureRecord,
    span: (u32, u32),
) {
    emit_make_callable_as(cx, dst, record, record.is_arrow, span);
}

/// [`emit_make_callable`] that always yields a closure object (methods).
pub(crate) fn emit_make_callable_object(
    cx: &mut Compiler,
    dst: u16,
    record: &ClosureRecord,
    span: (u32, u32),
) {
    emit_make_callable_as(cx, dst, record, true, span);
}

fn emit_make_callable_as(
    cx: &mut Compiler,
    dst: u16,
    record: &ClosureRecord,
    closure_object: bool,
    span: (u32, u32),
) {
    // Creating an arrow snapshots this frame's receiver even when the
    // closure has no context slots. An ordinary method binds its own.
    cx.reads_receiver |= record.is_arrow;
    let function_const = cx.intern_function_id(record.function_id);
    // A closure context that is statically `undefined` needs no operand.
    let context_empty = record.ctx == CtxReg::Closure && cx.closure_context_empty;
    if record.needs_context && !context_empty {
        cx.emit_ctx(
            Op::MakeClosure,
            [
                Operand::Register(dst),
                Operand::ConstIndex(function_const),
                Operand::Register(0),
            ],
            2,
            record.ctx,
            span,
        );
    } else if closure_object {
        // No context to capture: close over `undefined`.
        cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
        cx.emit(
            Op::MakeClosure,
            [
                Operand::Register(dst),
                Operand::ConstIndex(function_const),
                Operand::Register(dst),
            ],
            span,
        );
    } else {
        cx.emit(
            Op::MakeFunction,
            [Operand::Register(dst), Operand::ConstIndex(function_const)],
            span,
        );
    }
}

/// §10.2.11 / §15.2.1 — it is a Syntax Error if any element of the
/// BoundNames of FormalParameters also occurs in the
/// LexicallyDeclaredNames of the function body.
fn validate_no_param_lexical_conflict(
    params: &Formals<'_>,
    lex_names: &[(String, bool)],
    span: (u32, u32),
) -> Result<(), CompileError> {
    for (name, _) in lex_names {
        if params.contains(name) {
            let message = format!(
                "SyntaxError: lexical declaration `{name}` shadows a formal parameter (§15.2.1)"
            );
            return Err(CompileError::Syntax {
                messages: vec![message.clone()],
                diagnostics: vec![crate::SyntaxDiagnostic {
                    code: "PARAM_LEXICAL_CONFLICT".to_string(),
                    message,
                    range: Some(span),
                    help: None,
                }],
            });
        }
    }
    Ok(())
}
