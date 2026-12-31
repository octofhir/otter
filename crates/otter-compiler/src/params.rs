//! Formal parameter binding and validation lowering.
//!
//! # Contents
//! - simple and rest parameter compilation
//! - parameter defaults through normal expression and guarded eval lowering
//! - one ordered binding list for validation, declaration and argument mapping
//! - mapped arguments binding metadata
//!
//! # Invariants
//! - Parameter order follows source order and preserves mapped arguments aliases.
//! - Uncaptured simple formals bind their incoming ABI registers without a
//!   second local slot or prologue copy; captured or mapped formals live in
//!   slots of the parameter scope's context.
//!
//! # See also
//! - `functions` for function body lowering

use crate::*;
use oxc_ast::ast::{BindingPattern, FormalParameters};

/// FunctionDeclarationInstantiation uses first-declaration order for storage,
/// but the last incoming register for each duplicate sloppy parameter.
/// Pattern leaves, rest and defaults require initialization by lowering.
pub(crate) struct Formals<'r> {
    pub names: Vec<&'r str>,
    registers: HashMap<&'r str, Option<u16>>,
    pub simple: bool,
    pub has_expressions: bool,
    pub length: u16,
}

impl<'r> Formals<'r> {
    pub fn analyze(
        params: &'r FormalParameters<'_>,
        strict: bool,
        unique: bool,
        span: (u32, u32),
    ) -> Result<Self, CompileError> {
        let mut names = Vec::new();
        let mut registers = HashMap::default();
        let mut duplicate = None;
        let mut restricted = None;
        let mut simple = params.rest.is_none();
        let mut has_expressions = false;
        let mut length = None;
        let count = u16::try_from(params.items.len()).expect("too many parameters");
        let mut bind = |name: &'r str, register| {
            if strict && matches!(name, "eval" | "arguments") {
                restricted.get_or_insert(name);
            }
            if registers.insert(name, register).is_none() {
                names.push(name);
            } else {
                duplicate.get_or_insert(name);
            }
        };
        for (ordinal, param) in params.items.iter().enumerate() {
            let ordinal = ordinal as u16;
            if param.initializer.is_none()
                && let BindingPattern::BindingIdentifier(id) = &param.pattern
            {
                bind(id.name.as_str(), Some(ordinal));
                continue;
            }
            simple = false;
            // Nested defaults and computed keys split the parameter and body
            // environments, but only a top-level default ends Function.length.
            if param.initializer.is_some()
                || matches!(param.pattern, BindingPattern::AssignmentPattern(_))
            {
                length.get_or_insert(ordinal);
                has_expressions = true;
            }
            has_expressions |=
                for_each_bound_identifier(&param.pattern, &mut |name, _| bind(name, None));
        }
        if let Some(rest) = &params.rest {
            has_expressions |=
                for_each_bound_identifier(&rest.rest.argument, &mut |name, _| bind(name, None));
        }
        if let Some(name) = restricted {
            return Err(CompileError::Unsupported {
                node: format!("restricted formal parameter name `{name}` in strict function"),
                span,
            });
        }
        if (strict || unique || !simple)
            && let Some(name) = duplicate
        {
            return Err(CompileError::Unsupported {
                node: format!("redeclaration of `{name}` in same scope"),
                span,
            });
        }
        Ok(Self {
            names,
            registers,
            simple,
            has_expressions,
            length: length.unwrap_or(count),
        })
    }

    pub fn contains(&self, name: &str) -> bool {
        self.registers.contains_key(name)
    }

    /// Declare all bindings before any initializer runs (§10.2.11 steps 21–26).
    pub fn declare(&self, parent: &mut Compiler, span: (u32, u32)) -> Result<(), CompileError> {
        let kind = otter_bytecode::SlotKind::Param {
            checked: self.has_expressions,
        };
        for &name in &self.names {
            if let Some(reg) = self.registers[name] {
                parent.declare_parameter_binding(name, reg, kind, span)?;
            } else {
                parent.declare_binding(name, kind, span)?;
            }
        }
        Ok(())
    }

    /// Initialize in argument order. Record aliases while the incoming register
    /// and the destination are both known, skipping superseded duplicates.
    /// Return the backing for scalar reads if all aliases permit them.
    pub fn initialize(
        &self,
        parent: &mut Compiler,
        params: &FormalParameters<'_>,
        mapped: bool,
        span: (u32, u32),
    ) -> Result<Option<otter_bytecode::ArgumentReadSource>, CompileError> {
        debug_assert!(!mapped || self.simple);
        let mut source = Some(otter_bytecode::ArgumentReadSource::Actuals);
        let duplicates = self.simple && self.names.len() != params.items.len();
        for (ordinal, param) in params.items.iter().enumerate() {
            let ordinal = ordinal as u16;
            if param.initializer.is_none()
                && let BindingPattern::BindingIdentifier(id) = &param.pattern
            {
                let name = id.name.as_str();
                if duplicates && self.registers[name] != Some(ordinal) {
                    continue;
                }
                let storage = parent
                    .lookup_in_current_scope(name)
                    .expect("predeclared parameter")
                    .storage;
                if matches!(storage, BindingStorage::Slot { .. }) {
                    parent.emit_store_storage(ordinal, storage, span);
                }
                parent.mark_initialized(name);
                if mapped && let Some(storage) = storage.to_argument_storage() {
                    let frame = parent.top_mut();
                    if let ArgumentBindingStorage::Context { reg, .. } = storage {
                        frame.mapped_arguments_ctx.get_or_insert(reg);
                    }
                    source = source.and_then(|current| current.include(storage));
                    frame
                        .code
                        .mapped_argument_bindings
                        .push(MappedArgumentBinding {
                            argument_index: ordinal,
                            storage,
                        });
                }
            } else {
                // Top-level defaults live on the formal. Nested defaults are
                // part of the pattern. Only an actual direct eval can conflict
                // with the parameter environment during declaration instantiation.
                if let Some(init) = &param.initializer {
                    let name = match &param.pattern {
                        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
                        _ => None,
                    };
                    apply_default_into_with_name(parent, ordinal, init, name, span)?;
                }
                bind_pattern(
                    parent,
                    &param.pattern,
                    BindingMode::Initialize,
                    ordinal,
                    span,
                )?;
            }
        }
        if let Some(rest) = &params.rest {
            let value = parent.alloc_scratch();
            parent.emit(Op::CollectRest, [Operand::Register(value)], span);
            bind_pattern(
                parent,
                &rest.rest.argument,
                BindingMode::Initialize,
                value,
                span,
            )?;
        }
        Ok(source)
    }
}
