//! Super constructor lookup and super-member lowering for class methods.
//!
//! # Contents
//! - [`load_super_constructor`] - read the live parent before argument evaluation.
//! - [`compile_super_element`] - read a computed super reference and retain its receiver.
//! - [`compile_super_member_load`] - lower `super.name` property reads.
//! - [`emit_super_base`] - capture the home and its prototype for a write.
//!
//! # Invariants
//! - Super operations resolve through the class-scope slots installed by the parent class lowering.
//! - Explicit and default constructors both read the live class prototype.
//! - Calls preserve the current frame's `this` binding.
//!
//! # See also
//! - [`super`]

use super::{CLASS_SELF_NAME, load_synthetic_capture, super_home_binding_name};
use crate::*;

/// §13.3.7.2 GetSuperConstructor runs before argument evaluation. A prior
/// Object.setPrototypeOf can change the parent after class definition.
pub(crate) fn load_super_constructor(
    cx: &mut Compiler,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let class = load_synthetic_capture(cx, CLASS_SELF_NAME, span)?;
    let parent = cx.alloc_scratch();
    cx.emit(
        Op::GetPrototype,
        [Operand::Register(parent), Operand::Register(class)],
        span,
    );
    Ok(parent)
}

/// A computed super reference checks this before evaluating its key.
/// An immediate call keeps that receiver for the eventual method invocation.
pub(crate) fn compile_super_element(
    cx: &mut Compiler,
    key: &Expression<'_>,
    span: (u32, u32),
) -> Result<(u16, u16), CompileError> {
    let home_reg = load_synthetic_capture(cx, super_home_binding_name(cx), span)?;
    // §13.3.7.1 step 2 — `GetThisBinding` runs before the key
    // expression is evaluated. A `LoadThis` here surfaces the
    // derived-constructor TDZ ReferenceError before any side
    // effects in the key expression (e.g. `super[super()]`).
    let this_guard = cx.alloc_scratch();
    cx.emit_load_this(this_guard, span);
    let idx = compile_expr(cx, key, span)?;
    let dst = cx.alloc_scratch();
    cx.emit(
        Op::LoadSuperElement,
        [
            Operand::Register(dst),
            Operand::Register(home_reg),
            Operand::Register(idx),
        ],
        span,
    );
    Ok((dst, this_guard))
}

/// Resolve the super-store base — the home object's live
/// [[GetPrototypeOf]] — into a register. §13.3.5.3
/// MakeSuperPropertyReference reads the base when the reference is
/// made (before the RHS evaluates), so every `super.X = V` lowering
/// materialises it eagerly and hands the base to the store op.
pub(crate) fn emit_super_base(
    cx: &mut Compiler,
    span: (u32, u32),
) -> Result<(u16, u16), CompileError> {
    let home_reg = load_synthetic_capture(cx, super_home_binding_name(cx), span)?;
    let base = cx.alloc_scratch();
    cx.emit(
        Op::GetPrototype,
        [Operand::Register(base), Operand::Register(home_reg)],
        span,
    );
    Ok((home_reg, base))
}

/// Both reads and calls use the frame's this binding for inherited getters.
pub(crate) fn compile_super_member_load(
    cx: &mut Compiler,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let home_reg = load_synthetic_capture(cx, super_home_binding_name(cx), span)?;
    let name_idx = cx.intern_string_constant(name);
    let dst = cx.alloc_scratch();
    cx.emit(
        Op::LoadSuperProperty,
        [
            Operand::Register(dst),
            Operand::Register(home_reg),
            Operand::ConstIndex(name_idx),
        ],
        span,
    );
    Ok(dst)
}
