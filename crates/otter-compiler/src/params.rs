//! Formal parameter binding and validation lowering.
//!
//! # Contents
//! - simple and rest parameter compilation
//! - parameter defaults through normal expression and guarded eval lowering
//! - [Formals] records binding order and incoming registers during capture.
//! - mapped arguments binding metadata
//!
//! # Invariants
//! - Parameter order follows source order and preserves mapped arguments aliases.
//! - Uncaptured simple formals bind their incoming ABI registers without a
//!   second local slot or prologue copy; captured or mapped formals live in
//!   slots of the parameter scope's context.
//!
//! # See also
//! - [crate::capture] records one layout per function, including lazy bodies.
//! - [crate::functions] consumes that layout during lowering.

use crate::capture::for_each_bound_identifier;
use crate::*;
use oxc_ast::ast::{BindingPattern, FormalParameters};

/// FunctionDeclarationInstantiation uses first-declaration order for storage,
/// but the last incoming register for each duplicate sloppy parameter.
/// Pattern leaves, rest and defaults require initialization by lowering.
#[derive(Debug, Default)]
pub(crate) struct Formals {
    registers: indexmap::IndexMap<capture::NameId, Option<u16>, rustc_hash::FxBuildHasher>,
    pub simple: bool,
    pub has_expressions: bool,
    pub length: u16,
    pub body_strict: bool,
}

impl Formals {
    /// Resolve BoundNames once. A later default can make an earlier
    /// duplicate invalid, so report duplicates after the last parameter.
    pub(crate) fn analyze(
        params: &FormalParameters<'_>,
        body_strict: bool,
        unique: bool,
        unit: &mut capture::CaptureFacts,
        mut early: Option<&mut strict_validation::EarlyErrors>,
    ) -> Self {
        let mut result = Self {
            simple: params.rest.is_none(),
            length: params.items.len() as u16,
            body_strict,
            ..Default::default()
        };
        let strict = body_strict || early.as_ref().is_some_and(|e| e.is_strict());
        let mut duplicate = None;
        let mut bind = |name: &str, span, register| {
            if strict
                && matches!(name, "eval" | "arguments")
                && let Some(early) = &mut early
            {
                early.declaration_error(
                    "STRICT_RESTRICTED_FORMAL",
                    name,
                    "is not a valid parameter in strict code",
                    Some(span),
                );
            }
            let id = unit.intern(name);
            if result.registers.insert(id, register).is_some() {
                duplicate.get_or_insert((id, span));
            }
        };
        for (index, param) in params.items.iter().enumerate() {
            let index = index as u16;
            if param.initializer.is_none()
                && let BindingPattern::BindingIdentifier(id) = &param.pattern
            {
                bind(id.name.as_str(), id.span, Some(index));
                continue;
            }
            result.simple = false;
            if param.initializer.is_some()
                || matches!(param.pattern, BindingPattern::AssignmentPattern(_))
            {
                result.length = result.length.min(index);
                result.has_expressions = true;
            }
            result.has_expressions |=
                for_each_bound_identifier(&param.pattern, &mut |name, span| bind(name, span, None));
        }
        if let Some(rest) = &params.rest {
            result.has_expressions |=
                for_each_bound_identifier(&rest.rest.argument, &mut |name, span| {
                    bind(name, span, None)
                });
        }
        if (strict || unique || !result.simple)
            && let Some((id, span)) = duplicate
            && let Some(early) = early
        {
            early.declaration_error(
                "DUPLICATE_FORMAL",
                unit.name(id),
                "is a duplicate parameter",
                Some(span),
            );
        }
        result
    }

    pub(crate) fn contains(&self, name: capture::NameId) -> bool {
        self.registers.contains_key(&name)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = capture::NameId> + '_ {
        self.registers.keys().copied()
    }

    /// Declare all bindings before any initializer runs (§10.2.11 steps 21–26).
    pub fn declare(
        &self,
        parent: &mut Compiler,
        mapped: bool,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        let kind = otter_bytecode::SlotKind::Param {
            checked: self.has_expressions,
        };
        let unit = Rc::clone(&parent.capture);
        for (&id, &register) in &self.registers {
            let name = unit.name(id);
            let needs_slot = mapped || parent.captured_names.contains(name);
            parent.declare_storage(name, kind, span, needs_slot, register)?;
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
        let duplicates = self.simple && self.registers.len() != params.items.len();
        for (ordinal, param) in params.items.iter().enumerate() {
            let ordinal = ordinal as u16;
            if param.initializer.is_none()
                && let BindingPattern::BindingIdentifier(id) = &param.pattern
            {
                let name = id.name.as_str();
                if duplicates
                    && self.registers[&parent.capture.id_of(name).expect("analyzed parameter")]
                        != Some(ordinal)
                {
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
                Pattern::binding(&param.pattern, BindingMode::Initialize).parameter(
                    parent,
                    ordinal,
                    param.initializer.as_deref(),
                    span,
                )?;
            }
        }
        if let Some(rest) = &params.rest {
            let mark = parent.scratch;
            let value = parent.alloc_scratch();
            parent.emit(Op::CollectRest, [Operand::Register(value)], span);
            Pattern::binding(&rest.rest.argument, BindingMode::Initialize)
                .bind_value(parent, value, span)?;
            parent.reset_scratch(mark);
        }
        Ok(source)
    }
}
