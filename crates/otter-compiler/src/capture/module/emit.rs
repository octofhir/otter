//! Emit a single module initializer from the captured unit.
//!
//! # Contents
//! - [ModuleAnalysis::compile] emits instantiation and evaluation.
//! - [emit_default] and [emit_star] handle module-only evaluation effects.
//!
//! # Invariants
//! - The runtime shares descriptor zero between both invocations.
//! - Register zero is always the module environment. Only nested writers
//!   need to load that environment through the closure context.
//! - Static edges and exported locals come from the same parser arena.
//!   The statement emitter never resolves a module item.
//!
//! # See also
//! - [super::analyze_module] for declaration and edge collection.
//! - [crate::module_link] for fragment relocation.

use crate::*;
use oxc_ast::ast::{Declaration, ExportDefaultDeclarationKind as DefaultKind};

impl ModuleAnalysis<'_, '_> {
    /// Lower an analyzed module independently of host resolution.
    /// Declaration sites and function keys belong to this exact parse.
    ///
    /// # Errors
    /// Returns a compile error for invalid or unsupported module syntax.
    pub fn compile(
        self,
        module_url: &str,
        options: CompileOptions,
    ) -> Result<CompiledModule, CompileError> {
        let program = self.program;
        let source_kind = self.source_kind;
        let unit_capture = self.capture?;
        let mut module = ModuleBuilder::new(program.source_text, module_url, true, None);
        let init_is_async = unit_capture.top_level_await;
        module.push_function(Function {
            name: "<module-init>".into(),
            span: (program.span.start, program.span.end),
            is_module: true,
            is_async: init_is_async,
            is_strict: true,
            // module_env, import_meta, link-phase flag (§16.2.1.7 — a
            // truthy third argument runs only the InitializeEnvironment
            // prologue and returns before the body).
            param_count: 3,
            ..Default::default()
        });

        let mut top = FunctionContext::new(&mut module).with_strict(true);
        top.captured_names = unit_capture.captured(unit_capture.unit(), false, false);
        // Hoisted function declarations instantiate during the link-phase
        // init invocation; the evaluation-phase invocation (a separate
        // frame over the same module context) must observe the same closure
        // values, so their bindings live in module-scope slots.
        let unit = Rc::new(unit_capture);
        let declarations = unit.declarations(&program.body);
        top.captured_names.extend(
            declarations
                .functions
                .iter()
                .filter_map(|site| site.name.map(|id| unit.name(id).to_owned())),
        );
        top.contains_direct_eval = unit.unit_contains_eval();

        let requests = otter_bytecode::ModuleRequests {
            referrer: module_url.to_owned(),
            edges: self.requests,
            bindings: self.bindings,
        };
        top.module_exports = Some(self.exported_names);

        let mut cx = Compiler::new(module, top, Rc::clone(&unit));
        cx.requests = Some(&requests);
        cx.lazy_unit = crate::entry::lazy_unit(options, source_kind, true);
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
        pre_declare_var_bindings(&mut cx, declarations, span0)?;
        pre_declare_lexical_bindings(&mut cx, &declarations.lexicals, span0)?;
        declarations.instantiate(&mut cx, &program.body)?;
        // Link phase ends here — the body belongs to evaluation.
        cx.emit(Op::ReturnUndefined, [], span0);
        cx.patch_branch_to_here(eval_phase_jump);

        let mut stars = self.stars.into_iter();
        for stmt in &program.body {
            let mark = cx.scratch;
            match stmt {
                // Analysis consumed the bindings. No evaluation work remains.
                Statement::ImportDeclaration(_)
                | Statement::ExportNamedDeclaration(_)
                | Statement::ExportFromDeclaration(_) => continue,
                Statement::ExportAllDeclaration(decl) => {
                    if decl.exported.is_some() || decl.export_kind.is_type() {
                        continue;
                    }
                    let index = stars.next().expect("each plain star has a request");
                    emit_star(&mut cx, index, stmt_span(stmt));
                }
                Statement::ExportDeclaration(decl) => {
                    if is_erased_ts_statement(stmt) {
                        continue;
                    }
                    match &decl.declaration {
                        Declaration::VariableDeclaration(v) => {
                            compile_variable_declaration(&mut cx, v)?
                        }
                        Declaration::ClassDeclaration(c) => compile_class_declaration(&mut cx, c)?,
                        // Module code is strict. There is no Annex B assignment.
                        Declaration::FunctionDeclaration(_) => continue,
                        _ => {
                            return Err(CompileError::Unsupported {
                                node: "non-runtime export declaration".into(),
                                span: stmt_span(stmt),
                            });
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(decl) => {
                    emit_default(&mut cx, &decl.declaration, stmt_span(stmt))?;
                }
                _ => {
                    compile_statement(&mut cx, stmt)?;
                    continue;
                }
            }
            cx.reset_scratch(mark);
        }
        debug_assert!(stars.next().is_none());
        cx.exit_scope();

        cx.emit(Op::ReturnUndefined, [], span0);

        let mut bytecode = cx
            .finish_entry("module")?
            .finish(module_url.to_owned(), source_kind);
        if !requests.edges.is_empty() {
            bytecode.module_resolutions.push(requests);
        }
        let metadata = CompiledModuleMetadata::span_only_from_bytecode(&bytecode)?;
        Ok(CompiledModule {
            bytecode,
            metadata,
            exports: self.exports,
        })
    }
}

fn emit_default(
    cx: &mut Compiler,
    decl: &DefaultKind<'_>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let value = match decl {
        // Both forms of function declaration were installed at link time.
        DefaultKind::FunctionDeclaration(_) => return Ok(()),
        DefaultKind::ClassDeclaration(c) if c.id.is_some() => {
            return compile_class_declaration(cx, c);
        }
        DefaultKind::ClassDeclaration(c) => compile_class(cx, c, Some("default"))?,
        other => {
            let expr = other
                .as_expression()
                .ok_or_else(|| CompileError::Unsupported {
                    node: "ExportDefaultDeclaration: unsupported declaration kind".into(),
                    span,
                })?;
            compile_expr_with_inferred_name(cx, expr, "default", span)?
        }
    };
    cx.emit_store_property(0, "default", value, span);
    Ok(())
}

/// A host environment may supply additional names at evaluation.
fn emit_star(cx: &mut Compiler, index: u32, span: (u32, u32)) {
    let target = cx.module.intern_constant(Constant::ModuleRequest { index });
    let src = cx.alloc_scratch();
    cx.emit(
        Op::ImportNamespace,
        [
            Operand::Register(src),
            Operand::ConstIndex(target),
            Operand::Imm32(otter_bytecode::NamespaceMode::StarSource as i32),
        ],
        span,
    );
    cx.emit(
        Op::StarReexport,
        [Operand::Register(0), Operand::Register(src)],
        span,
    );
}
