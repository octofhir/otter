//! The CommonJS module wrapper: the one compile unit a CommonJS body becomes.
//!
//! # Contents
//! - [`compile_import`] emits an ES initializer from visible export writes.
//! - [`wrapper_source`] formats
//!   `(function (exports, require, module, __filename, __dirname) { <body>\n})`.
//!
//! # Invariants
//! - The import initializer uses the normal require cache and publishes one
//!   snapshot per discovered name. Only evaluation may run the file.
//! - The whole prologue sits on line 1, so body line `N` is wrapped line `N`;
//!   the module's source registers the prologue length, so line-1 columns are
//!   the file's own too, as Node's `compileFunction` reports them.
//! - File modules wrapped at run time and builtin modules wrapped at product
//!   build time use this one text, so positions and
//!   `Function.prototype.toString` agree between them.
//!
//! # See also
//! - `otter_vm::NativeScope::run_compiled_expression` runs the wrapper.

use crate::{
    CompileError, CompiledExport, CompiledModule, Compiler, Constant, Op, Operand, Program,
    SyntaxSourceKind,
};
use Operand::{ConstIndex as K, Register as R};

/// The text before a CommonJS body.
pub const WRAPPER_PREFIX: &str = "(function (exports, require, module, __filename, __dirname) { ";

/// The text after a CommonJS body.
pub const WRAPPER_SUFFIX: &str = "\n})";

/// The source of the function a CommonJS module body runs in.
///
/// A hashbang line is a comment only at the very start of a script; inside
/// the wrapper it becomes a line comment of the same length, so every
/// position after it is unchanged.
#[must_use]
pub fn wrapper_source(body: &str) -> String {
    let mut source =
        String::with_capacity(WRAPPER_PREFIX.len() + body.len() + WRAPPER_SUFFIX.len());
    source.push_str(WRAPPER_PREFIX);
    match body.strip_prefix("#!") {
        Some(rest) => {
            source.push_str("//");
            source.push_str(rest);
        }
        None => source.push_str(body),
    }
    source.push_str(WRAPPER_SUFFIX);
    source
}

/// Lower an imported CommonJS file to an ES initializer without generating
/// or parsing intermediate JavaScript. The runtime supplies the require path.
///
/// # Errors
/// Returns a compile error if the code or source map exceeds its limits.
pub(crate) fn compile_import(
    program: &Program<'_>,
    kind: SyntaxSourceKind,
    url: &str,
    path: &str,
) -> Result<CompiledModule, CompileError> {
    use otter_bytecode::{
        ImportBinding, ModuleRequestKind, ModuleRequests, ModuleResolution,
        wordcode::RegisterListBuilder,
    };
    let span = (program.span.start, program.span.end);
    let mut cx = Compiler::module_initializer(url);
    let edge = cx
        .module
        .intern_constant(Constant::ModuleRequest { index: 0 });
    let default = cx.module.intern_name("default");
    let module = cx.alloc_scratch();
    cx.emit(
        Op::LoadImportBinding,
        [R(module), K(edge), K(default)],
        span,
    );
    // createRequire(path)(path) uses the same argument and receiver
    // conventions as a source method call followed by a free call.
    let mut args = RegisterListBuilder::default();
    args.push(cx.emit_string(path, span));
    let create = cx.module.intern_name("createRequire");
    let require = cx.alloc_scratch();
    cx.emit_variadic(
        Op::CallMethodValue,
        &[R(require), R(module), K(create)],
        &args,
        span,
    );
    cx.reset_scratch(module);
    let exports = cx.alloc_scratch();
    cx.emit_variadic(Op::Call, &[R(exports), R(require)], &args, span);
    let mark = cx.scratch;
    let mut bindings = vec![CompiledExport::Local {
        name: "default".into(),
        local: "default".into(),
    }];
    cx.emit_store_property(0, "default", exports, span);
    for name in commonjs_export_names(program) {
        cx.reset_scratch(mark);
        let value = cx.alloc_scratch();
        cx.emit_load_property(value, exports, &name, span);
        cx.emit_store_property(0, &name, value, span);
        bindings.push(CompiledExport::Local {
            local: name.clone(),
            name,
        });
    }
    cx.emit(Op::ReturnUndefined, [], span);
    let mut bytecode = cx
        .finish_entry("CommonJS import")?
        .finish(url.to_owned(), kind);
    bytecode.module_resolutions.push(ModuleRequests {
        referrer: url.to_owned(),
        edges: vec![ModuleResolution {
            specifier: "node:module".into(),
            kind: ModuleRequestKind::Eager,
            attr_type: None,
            target: None,
        }],
        bindings: vec![ImportBinding {
            local: "module".into(),
            request: 0,
            name: Some("default".into()),
        }],
    });
    let mut compiled = CompiledModule::from_bytecode(bytecode)?;
    compiled.exports = bindings;
    Ok(compiled)
}

/// Names a CommonJS file assigns onto its exports, in first-seen order.
///
/// This is the same job `cjs-module-lexer` does for Node: an `import` of a
/// CommonJS file needs the names up front, because ES module linking resolves
/// bindings before anything runs. Recognized shapes are the ones that carry a
/// statically visible name — `exports.x = …`, `module.exports.x = …`,
/// `module.exports = { x }`, and `Object.defineProperty(exports, "x", …)`.
fn commonjs_export_names(program: &Program<'_>) -> indexmap::IndexSet<String> {
    use oxc_ast::ast::{Expression, MemberExpression, ObjectPropertyKind};
    use oxc_ast_visit::Visit;

    #[derive(Default)]
    struct ExportNameFinder {
        names: indexmap::IndexSet<String>,
    }

    impl ExportNameFinder {
        fn push(&mut self, name: &str) {
            // These are export names, never local binding identifiers.
            if name != "default" && !self.names.contains(name) {
                self.names.insert(name.to_string());
            }
        }

        /// `exports` or `module.exports` — the two objects a name can land on.
        fn is_exports_target(expression: &Expression<'_>) -> bool {
            match expression {
                Expression::Identifier(identifier) => identifier.name == "exports",
                Expression::StaticMemberExpression(member) => {
                    member.property.name == "exports"
                        && matches!(
                            &member.object,
                            Expression::Identifier(object) if object.name == "module"
                        )
                }
                _ => false,
            }
        }
    }

    impl<'a> Visit<'a> for ExportNameFinder {
        fn visit_assignment_expression(&mut self, node: &oxc_ast::ast::AssignmentExpression<'a>) {
            if let Some(MemberExpression::StaticMemberExpression(member)) =
                node.left.as_member_expression()
            {
                if Self::is_exports_target(&member.object) {
                    self.push(member.property.name.as_str());
                } else if member.property.name == "exports"
                    && matches!(&member.object, Expression::Identifier(object) if object.name == "module")
                    && let Expression::ObjectExpression(object) = &node.right
                {
                    for property in &object.properties {
                        if let ObjectPropertyKind::ObjectProperty(property) = property
                            && !property.computed
                            && let Some(name) = property.key.static_name()
                            && let Some(name) = name.as_str()
                        {
                            self.push(name);
                        }
                    }
                }
            }
            oxc_ast_visit::walk::walk_assignment_expression(self, node);
        }

        fn visit_call_expression(&mut self, node: &oxc_ast::ast::CallExpression<'a>) {
            if let Expression::StaticMemberExpression(callee) = &node.callee
                && callee.property.name == "defineProperty"
                && matches!(&callee.object, Expression::Identifier(object) if object.name == "Object")
                && node.arguments.len() >= 2
                && node
                    .arguments
                    .first()
                    .and_then(|argument| argument.as_expression())
                    .is_some_and(Self::is_exports_target)
                && let Some(Expression::StringLiteral(name)) = node
                    .arguments
                    .get(1)
                    .and_then(|argument| argument.as_expression())
                && let Some(name) = name.value.as_str()
            {
                self.push(name);
            }
            oxc_ast_visit::walk::walk_call_expression(self, node);
        }
    }

    let mut finder = ExportNameFinder::default();
    finder.visit_program(program);
    finder.names
}

#[cfg(test)]
mod tests {
    #[test]
    fn wrapper_keeps_the_prologue_on_the_first_line() {
        assert_eq!(
            super::wrapper_source("a;\nb;"),
            "(function (exports, require, module, __filename, __dirname) { a;\nb;\n})"
        );
    }

    #[test]
    fn a_hashbang_line_becomes_a_comment_of_the_same_length() {
        assert_eq!(
            super::wrapper_source("#!/usr/bin/env node\na;"),
            "(function (exports, require, module, __filename, __dirname) { ///usr/bin/env node\na;\n})"
        );
    }
}
