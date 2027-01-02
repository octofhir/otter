//! Emit a single module initializer from the captured unit.
//!
//! # Contents
//! - [ModuleAnalysis::compile] emits instantiation and evaluation.
//! - [emit_default] initializes the default export. Star exports are link metadata.
//!
//! # Invariants
//! - The runtime shares descriptor zero between both invocations.
//! - Exports address the same context slots as local reads and writes.
//! - A module made only of requests and re-exports has no function table.
//! - Static edges and exported locals come from the same parser arena.
//!   The statement emitter never resolves a module item.
//!
//! # See also
//! - [super::analyze_module] for declaration and edge collection.
//! - [crate::module_link] for fragment relocation.

use crate::*;
use otter_bytecode::ModuleInit;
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
        let requests = otter_bytecode::ModuleRequests {
            referrer: module_url.to_owned(),
            edges: self.requests,
            bindings: self.bindings,
        };
        let span0 = (program.span.start, program.span.end);
        if self.runtime_items.is_empty() {
            return finish_fragment(
                module.finish(module_url.to_owned(), source_kind),
                requests,
                self.exports,
                span0,
            );
        }
        let init_is_async = unit_capture.top_level_await;
        let arity = ModuleInit::arity(self.uses_import_meta);
        module.push_function(Function {
            name: "<module-init>".into(),
            span: (program.span.start, program.span.end),
            is_module: true,
            is_async: init_is_async,
            is_strict: true,
            param_count: arity,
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
        let default_slot = self.exports.locals.contains_key("default");
        top.module_exports = Some(Box::new(self.exports));

        let mut cx = Compiler::new(module, top, Rc::clone(&unit));
        cx.requests = Some(&requests);
        cx.lazy_unit = crate::entry::lazy_unit(options, source_kind, true);
        // The module scope's context (descriptor 0) is allocated by the runtime
        // once per module and handed to both `<module-init>` invocations (link
        // and evaluation) as their closure context.
        cx.enter_module_scope();
        cx.scratch = arity;
        let eval_phase_jump =
            cx.emit_branch_placeholder(Op::JumpIfFalse, Some(ModuleInit::LINK_PHASE), span0);
        if default_slot {
            cx.declare_binding("default", otter_bytecode::SlotKind::Const, span0)?;
        }
        if self.uses_import_meta {
            let storage = cx.declare_forced_slot(
                crate::compiler::IMPORT_META_BINDING,
                otter_bytecode::SlotKind::ImportMeta,
                span0,
            )?;
            cx.mark_initialized(crate::compiler::IMPORT_META_BINDING);
            cx.emit_store_storage(ModuleInit::IMPORT_META, storage, span0);
        }

        // §16.2.1.7. Before lexical and function declarations, the only
        // source bindings in this scope are the hoisted vars.
        pre_declare_var_bindings(&mut cx, declarations, span0)?;
        pre_declare_lexical_bindings(&mut cx, &declarations.lexicals, span0)?;
        declarations.instantiate(&mut cx, &program.body)?;
        // Link phase ends here — the body belongs to evaluation.
        cx.emit(Op::ReturnUndefined, [], span0);
        cx.patch_branch_to_here(eval_phase_jump);

        for index in self.runtime_items {
            let stmt = &program.body[index as usize];
            let mark = cx.scratch;
            match stmt {
                Statement::ExportDeclaration(decl) => {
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
        cx.exit_scope();

        cx.emit(Op::ReturnUndefined, [], span0);

        let exports = cx.module_exports.take().expect("module scope");
        let bytecode = cx
            .finish_entry("module")?
            .finish(module_url.to_owned(), source_kind);
        finish_fragment(bytecode, requests, *exports, span0)
    }
}

fn finish_fragment(
    mut bytecode: otter_bytecode::BytecodeModule,
    requests: otter_bytecode::ModuleRequests,
    exports: super::ExportBindings,
    span: (u32, u32),
) -> Result<CompiledModule, CompileError> {
    if let Some(name) = exports.locals.keys().min() {
        return Err(CompileError::Unsupported {
            node: format!("export without runtime binding: {name}"),
            span,
        });
    }
    if !requests.edges.is_empty() {
        bytecode.module_resolutions.push(requests);
    }
    let metadata = CompiledModuleMetadata::span_only_from_bytecode(&bytecode)?;
    Ok(CompiledModule {
        bytecode,
        metadata,
        exports: exports.resolved,
    })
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
    cx.initialize_declaration(
        "default",
        cx.lookup_in_current_scope("default"),
        value,
        span,
    )
}
