//! Formal parameter storage and initialization.
//!
//! # Contents
//! - simple and rest parameter compilation
//! - parameter defaults through normal expression and guarded eval lowering
//! - [Formals] records binding order and incoming registers during capture.
//! - mapped arguments binding metadata
//!
//! # Invariants
//! - Simple parameters initialize directly at declaration. A mapped formal
//!   always occupies a slot in the same local parameter context.
//! - Pattern and default initializers execute in argument order after all
//!   names and the arguments object are available.
//! - Uncaptured simple formals bind their incoming ABI registers without a
//!   second local slot or prologue copy; captured or mapped formals live in
//!   slots of the parameter scope's context.
//!
//! # See also
//! - [crate::capture] validates and records one layout per function during the binding walk.
//! - [crate::functions] consumes that layout during lowering.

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
    /// The register map retains declaration order and the last incoming
    /// register of a duplicate sloppy formal.
    pub(crate) fn bind(&mut self, name: capture::NameId, register: Option<u16>) -> bool {
        self.registers.insert(name, register).is_none()
    }

    pub(crate) fn contains(&self, name: capture::NameId) -> bool {
        self.registers.contains_key(&name)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = capture::NameId> + '_ {
        self.registers.keys().copied()
    }

    /// Declare every binding before any parameter expression can run.
    /// A simple list has no observable initializers. Its incoming registers
    /// and final aliases are known here, including duplicate sloppy names.
    pub fn declare(
        &self,
        parent: &mut Compiler,
        params: &FormalParameters<'_>,
        mapped: bool,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        debug_assert!(!mapped || self.simple);
        let kind = otter_bytecode::SlotKind::Param {
            checked: self.has_expressions,
        };
        let unit = Rc::clone(&parent.capture);
        for (&id, &register) in &self.registers {
            let name = unit.name(id);
            let needs_slot = mapped || parent.captured_names.contains(name);
            let storage = parent.declare_storage(name, kind, span, needs_slot, register)?;
            if !self.simple {
                continue;
            }
            let ordinal = register.expect("simple parameter has an incoming register");
            if let BindingStorage::Slot { ctx, slot } = storage {
                parent.emit_store_storage(ordinal, storage, span);
                if mapped {
                    let crate::scope::CtxReg::Reg(reg) = ctx else {
                        unreachable!("parameter context belongs to the current frame");
                    };
                    parent
                        .top_mut()
                        .code
                        .mapped_argument_bindings
                        .push(MappedArgumentBinding {
                            argument_index: ordinal,
                            storage: ArgumentBindingStorage::Context { reg, slot },
                        });
                }
            }
            parent.mark_initialized(name);
            if let Some(annotation) = params.items[ordinal as usize].type_annotation.as_deref() {
                let hint = annotation_hint(parent, Some(annotation));
                parent.annotate_binding(name, hint);
            }
        }
        // First-declaration order and last-argument order may differ only
        // for repeated sloppy formals. The wordcode map is ordered by index.
        if mapped && self.registers.len() != params.items.len() {
            parent
                .top_mut()
                .code
                .mapped_argument_bindings
                .sort_unstable_by_key(|entry| entry.argument_index);
        }
        Ok(())
    }

    /// Evaluate a non-simple list in source order. A default can read
    /// arguments, run eval, or observe a later binding in its TDZ.
    pub fn initialize_patterns(
        parent: &mut Compiler,
        params: &FormalParameters<'_>,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        for (ordinal, param) in params.items.iter().enumerate() {
            Pattern::binding(&param.pattern, BindingMode::Initialize).parameter(
                parent,
                ordinal as u16,
                param.initializer.as_deref(),
                span,
            )?;
            // A pattern annotation describes its input, not the bound names.
            if let BindingPattern::BindingIdentifier(id) = &param.pattern
                && let Some(annotation) = param.type_annotation.as_deref()
            {
                let hint = annotation_hint(parent, Some(annotation));
                parent.annotate_binding(id.name.as_str(), hint);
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
        Ok(())
    }
}

impl FunctionContext {
    /// The published map is also the compiler's source of the context
    /// operand for collection, scalar reads and apply forwarding.
    pub(crate) fn mapped_argument_context(&self) -> Option<u16> {
        match self.code.mapped_argument_bindings.first()?.storage {
            ArgumentBindingStorage::Context { reg, .. } => Some(reg),
            ArgumentBindingStorage::Register { .. } => {
                unreachable!("mapped parameters require a context")
            }
        }
    }
}
