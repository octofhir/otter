//! Compile and invoke class static initializers in declaration order.
//!
//! # Contents
//! - [`StaticInitializer`] identifies the source that runs with the class as `this`.
//! - [`emit_static_initializer`] owns the shared function scope and call.
//!
//! # Invariants
//! - Both forms are strict, with a static home and no `arguments` binding.
//! - A field without an initializer needs no function or call.
//! - Only a block introduces declarations. Fields return the initializer value.
//!
//! # See also
//! - [`super::compile_class`] installs the value on the class.

use crate::*;

pub(super) enum StaticInitializer<'r, 'a> {
    Block(&'r oxc_allocator::Vec<'a, Statement<'a>>),
    Field(&'r Expression<'a>, Option<&'r str>),
}

pub(super) fn emit_static_initializer(
    parent: &mut Compiler,
    class_name: &str,
    class_reg: u16,
    init: StaticInitializer<'_, '_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let module = Rc::clone(&parent.top_mut().module);
    let mut child = FunctionContext::new(Rc::clone(&module))
        .with_strict(true)
        .with_module_url(parent.module_url.clone());

    child.new_target_allowed = true;
    child.super_binding = otter_bytecode::SuperBinding::Static;
    child.in_field_initializer = true;
    let label = match init {
        StaticInitializer::Block(body) => {
            let unit = &parent.capture;
            let facts = unit.static_block(body);
            child.captured_names = unit.captured(facts, false);
            child.contains_direct_eval = unit.contains_eval(facts);
            if child.contains_direct_eval {
                child.captured_names.extend(unit.own_names(facts, false));
            }

            "static-init"
        }
        StaticInitializer::Field(expr, _) => {
            child.contains_direct_eval = parent.capture.initializer_contains_eval(expr);
            "static-field-init"
        }
    };
    let parent_ctx = parent.innermost_ctx();
    child.closure_context_empty =
        parent_ctx == crate::scope::CtxReg::Closure && parent.closure_context_empty;
    parent.push(child);
    parent.enter_scope_with_flags(
        otter_bytecode::ScopeKind::Body,
        otter_bytecode::ScopeFlags {
            strict: true,
            var_scope: true,
            has_extension: false,
        },
    );

    let function_id = module.borrow_mut().push_function(Function {
        name: format!("{class_name}.<{label}>").into(),
        span,
        is_strict: true,
        is_method: true,
        module_url: parent.module_url.as_str().into(),
        ..Default::default()
    });

    let result: Result<(), CompileError> = (|| {
        match init {
            StaticInitializer::Block(body) => {
                let mut var_names: Vec<String> = Vec::new();
                hoist_var_names(body, &mut var_names);
                pre_declare_var_bindings(parent, &var_names, span)?;
                let mut lex_names: Vec<(String, bool)> = Vec::new();
                hoist_lexical_names(body, &mut lex_names);
                pre_declare_lexical_bindings(parent, &lex_names, span)?;
                hoist_function_declarations(parent, body)?;
                for stmt in body {
                    compile_discarded_statement(parent, stmt)?;
                }
                parent.emit(Op::ReturnUndefined, [], span);
            }
            StaticInitializer::Field(expr, name) => {
                let reg = match name {
                    Some(key) => {
                        crate::expr::compile_expr_with_inferred_name(parent, expr, key, span)?
                    }
                    None => compile_expr(parent, expr, span)?,
                };
                parent.emit(Op::Return, [Operand::Register(reg)], span);
            }
        }
        Ok(())
    })();
    parent.exit_scope();
    let child = parent.pop();
    result?;
    let needs_context = parent.finish_body(child, function_id, "function")?;

    let record = ClosureRecord {
        function_id,
        ctx: parent_ctx,
        needs_context,
        is_arrow: false,
    };
    let callable = parent.alloc_scratch();
    emit_make_callable(parent, callable, &record, span);
    let dst = parent.alloc_scratch();
    parent.emit(
        Op::CallWithThis,
        [
            Operand::Register(dst),
            Operand::Register(callable),
            Operand::Register(class_reg),
            Operand::ConstIndex(0),
        ],
        span,
    );
    Ok(dst)
}
