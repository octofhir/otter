//! Lexical storage of class identities, home objects and private names.
//!
//! # Contents
//! - [declare_home] installs [[HomeObject]] for class and object methods.
//! - [emit_super_base] and [emit_super_constructor] capture the current parent.
//! - [load_private_key] checks the brand of the declaring class when needed.
//!
//! # Invariants
//! - Class and initializer share a scope. Private names and brand share a
//!   scope. Nested computed keys may require those two scopes to differ.
//! - A super property uses the home object. A super call always uses the
//!   class itself. Both observe the live prototype at reference creation.
//!
//! # See also
//! - [super::initializers] and [Compiler::sibling_slot].

use crate::compiler::Resolved;
use crate::*;
use otter_bytecode::{SlotKind, SuperBinding};

/// Class-scope slot holding the prototype object instance methods belong
/// to — their [[HomeObject]]; `super.x` walks one hop up its
/// `[[Prototype]]` chain.
pub(super) const SUPER_HOME_NAME: &str = "%home";

/// The actual class constructor is the home of static members and the
/// source of the live parent constructor for `super()`.
pub(super) const CLASS_SELF_NAME: &str = "%class";

/// Always in the same scope as %class when a brand or fields exist.
pub(super) const INSTANCE_INITIALIZER: &str = "%initialize";

pub(crate) fn declare_home(
    cx: &mut Compiler,
    home: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let slot = cx.declare_forced_slot(SUPER_HOME_NAME, SlotKind::SuperHome, span)?;
    cx.emit_store_storage(home, slot, span);
    cx.mark_initialized(SUPER_HOME_NAME);
    Ok(())
}

pub(super) fn class_binding(
    cx: &Compiler,
    name: &str,
    span: (u32, u32),
) -> Result<Resolved, CompileError> {
    cx.resolve_internal(name)
        .ok_or_else(|| missing_binding(name, span))
}

fn missing_binding(name: &str, span: (u32, u32)) -> CompileError {
    CompileError::Unsupported {
        node: format!("missing lexical class binding {name}"),
        span,
    }
}

fn emit_parent(
    cx: &mut Compiler,
    name: &str,
    dst: u16,
    span: (u32, u32),
) -> Result<Resolved, CompileError> {
    let binding = class_binding(cx, name, span)?;
    cx.emit_binding_load(dst, name, &binding, span);
    cx.emit(
        Op::GetPrototype,
        [Operand::Register(dst), Operand::Register(dst)],
        span,
    );
    Ok(binding)
}

/// Retain the exact declaring scope for the instance initializer.
pub(crate) fn emit_super_constructor(
    cx: &mut Compiler,
    dst: u16,
    span: (u32, u32),
) -> Result<Resolved, CompileError> {
    emit_parent(cx, CLASS_SELF_NAME, dst, span)
}

pub(crate) fn emit_super_base(
    cx: &mut Compiler,
    dst: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let home = if cx.super_binding == SuperBinding::Static {
        CLASS_SELF_NAME
    } else {
        SUPER_HOME_NAME
    };
    emit_parent(cx, home, dst, span)?;
    Ok(())
}

/// Class-scope slot holding the private-methods brand symbol.
pub(super) const PRIVATE_BRAND_BINDING: &str = "%brand";

/// Class-scope slot name of private name `#name`.
pub(super) fn private_name_binding(name: &str) -> String {
    format!("#{name}")
}

/// Class-scope slot of the `idx`-th instance field's computed property
/// key, evaluated once at class-definition time per §15.7.14.
pub(super) fn field_key_binding_name(idx: usize) -> String {
    format!("%fieldkey_{idx}")
}

pub(super) fn load_class_binding(
    cx: &mut Compiler,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    cx.load_internal(name, span)
        .ok_or_else(|| missing_binding(name, span))
}

/// Resolve a private reference once. Only instance methods and accessors
/// require the receiver to carry the declaring class's own brand. Class
/// definitions and `#name in object` request just the key, without a receiver.
pub(crate) fn load_private_key(
    cx: &mut Compiler,
    receiver: Option<u16>,
    name: &str,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let binding = private_name_binding(name);
    let resolved = class_binding(cx, &binding, span)?;
    if let Some(receiver) = receiver
        && resolved.info.kind == otter_bytecode::SlotKind::PrivateMethod
    {
        let brand = cx
            .load_sibling(&resolved, PRIVATE_BRAND_BINDING, span)
            .ok_or_else(|| CompileError::Unsupported {
                node: format!("missing class brand for private method `#{name}`"),
                span,
            })?;
        cx.emit(
            Op::PrivateBrandCheck,
            [Operand::Register(receiver), Operand::Register(brand)],
            span,
        );
    }
    let dst = cx.alloc_scratch();
    cx.emit_binding_load(dst, &binding, &resolved, span);
    Ok(dst)
}

pub(super) fn declare_private_key(
    cx: &mut Compiler,
    binding: &str,
    name: &str,
    kind: SlotKind,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let storage = cx.declare_forced_slot(binding, kind, span)?;
    let mark = cx.scratch;
    // §6.2.12 — a dedicated Private Name carrier (not a plain
    // `Symbol(...)` call): the runtime marker keeps private access
    // out of Proxy traps and arms the §7.3.28 extensibility check.
    let key_reg = cx.alloc_scratch();
    let desc = cx.module.intern_constant(Constant::StringLiteral {
        utf16: std::iter::once(u16::from(b'#'))
            .chain(name.encode_utf16())
            .collect(),
    });
    cx.emit(
        Op::NewPrivateName,
        [Operand::Register(key_reg), Operand::ConstIndex(desc)],
        span,
    );
    cx.emit_store_storage(key_reg, storage, span);
    cx.mark_initialized(binding);
    cx.reset_scratch(mark);
    Ok(())
}
