//! Sloppy `with` statement lowering.
//!
//! A `with` statement opens a `With` scope whose one binding holds the
//! object environment. The binding is a context slot when the body contains
//! a closure or a direct eval (either can reach the object after the
//! statement's straight-line code), a register otherwise; every entry into
//! the statement creates a fresh object binding. Identifier sites inside
//! probe the object environments that are lexically inner to the name's
//! static binding.
//!
//! # Contents
//! - [`compile_with_statement`] installs the object environment.
//! - Identifier resolution supplies visible object bindings innermost first.
//! - [`emit_with_binding_probe`] / [`emit_with_get_binding_value`] /
//!   [`emit_with_set_mutable_binding`] — §9.1.1.2 object-record operations.
//!
//! # Invariants
//! - Capture analysis decides whether the object outlives the statement.
//! - Strict functions and modules still reject `with`.
//! - A direct eval inside a `with` body sees the object through its caller
//!   chain's `With` scope and rebuilds the same probe order.
//! - Callable objects participate in @@unscopables; null and primitives do not.
//!
//! # See also
//! - `expr::identifier` for identifier reads.

use crate::compiler::{LookupSite, NameRef, Resolved};
use crate::*;

/// Name of the `With` scope's object binding. Not an identifier, so it
/// never collides with a source binding.
pub(crate) const WITH_OBJECT_BINDING: &str = "%with";

pub(crate) fn compile_with_statement(
    cx: &mut Compiler,
    w: &oxc_ast::ast::WithStatement<'_>,
) -> Result<Option<u16>, CompileError> {
    let span = (w.span.start, w.span.end);
    cx.emit_completion_reset(span);
    if cx.is_strict {
        let message =
            "SyntaxError: `with` statements are not allowed in strict mode (§14.13)".to_string();
        return Err(CompileError::Syntax {
            messages: vec![message.clone()],
            diagnostics: vec![crate::SyntaxDiagnostic {
                code: "STRICT_MODE_WITH".to_string(),
                message,
                range: Some(span),
                help: None,
            }],
        });
    }

    let object_raw = compile_expr(cx, &w.object, span)?;
    // §14.11.2 step 2 — ToObject(expr): a primitive scope expression
    // resolves identifier lookups against its wrapper object;
    // `null` / `undefined` throw a TypeError here, before the body.
    let object = cx.alloc_scratch();
    cx.emit(
        Op::ToObject,
        [Operand::Register(object), Operand::Register(object_raw)],
        span,
    );
    cx.enter_scope(otter_bytecode::ScopeKind::With);
    let storage = if cx.capture.with_needs_context(w.span.start) {
        cx.declare_forced_slot(
            WITH_OBJECT_BINDING,
            otter_bytecode::SlotKind::WithObject,
            span,
        )
    } else {
        cx.declare_binding_with_capture(
            WITH_OBJECT_BINDING,
            otter_bytecode::SlotKind::WithObject,
            span,
            false,
        )
    };
    let storage = match storage {
        Ok(storage) => storage,
        Err(error) => {
            cx.exit_scope();
            return Err(error);
        }
    };
    cx.emit_store_storage(object, storage, span);
    cx.mark_initialized(WITH_OBJECT_BINDING);

    let outer = std::mem::replace(&mut cx.has_with, true);
    let result = compile_statement(cx, &w.body);
    cx.has_with = outer;
    cx.exit_scope();
    result
}

/// Select the innermost visible object once. WithEnvironment always
/// holds a ToObject result, so undefined unambiguously denotes a miss
/// and doubles as the receiver for a plain call.
pub(crate) fn emit_with_binding_probe(
    cx: &mut Compiler,
    name: &str,
    objects: &[(Resolved, Option<LookupSite>)],
    span: (u32, u32),
) -> Option<u16> {
    if objects.is_empty() {
        return None;
    }
    let object_reg = cx.alloc_scratch();
    let mark = cx.scratch;
    let key_idx = cx.intern_string_constant(name);
    let mut done_patches = Vec::new();

    // A nearer sloppy eval can introduce a binding at runtime. Test only
    // when crossing an extension boundary, before any observable object trap.
    let mut lexical_hits = Vec::new();
    for (object, extension) in objects {
        if let Some(site) = extension {
            let selected = cx
                .emit_resolve_ref(name, &NameRef::Global(Some(*site)), span)
                .expect("extension range");
            let miss = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(selected), span);
            lexical_hits.push(cx.emit_branch_placeholder(Op::Jump, None, span));
            cx.patch_branch_to_here(miss);
        }
        cx.emit_binding_load(object_reg, WITH_OBJECT_BINDING, object, span);
        let present = emit_has_property(cx, object_reg, key_idx, span);
        let next_env = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(present), span);
        let unscopables_sym = cx.alloc_scratch();
        cx.emit(
            Op::SymbolLoad,
            [
                Operand::Register(unscopables_sym),
                otter_bytecode::WellKnown::Unscopables.operand(),
            ],
            span,
        );
        let unscopables = cx.alloc_scratch();
        MemberReference::Computed(object_reg, unscopables_sym).load(cx, unscopables, span);
        let bind = crate::expr::branch_if_non_object(cx, unscopables, false, span);
        let blocked = cx.alloc_scratch();
        MemberReference::Named(unscopables, key_idx).load(cx, blocked, span);
        let next_env_for_blocked = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(blocked), span);
        for exit in bind {
            cx.patch_branch_to_here(exit);
        }
        done_patches.push(cx.emit_branch_placeholder(Op::Jump, None, span));
        cx.patch_branch_to_here(next_env_for_blocked);
        cx.patch_branch_to_here(next_env);
        cx.reset_scratch(mark);
    }

    for patch in lexical_hits {
        cx.patch_branch_to_here(patch);
    }
    cx.emit(Op::LoadUndefined, [Operand::Register(object_reg)], span);
    for patch in done_patches {
        cx.patch_branch_to_here(patch);
    }

    Some(object_reg)
}

/// §9.1.1.2.6 GetBindingValue through a `with` object environment —
/// the earlier HasBinding probe passed, but the spec RE-CHECKS
/// HasProperty (observable on proxy envs, and the @@unscopables
/// getter may have deleted the binding) before Get; a vanished
/// binding yields ReferenceError in strict code and `undefined`
/// otherwise.
pub(crate) fn emit_with_get_binding_value(
    cx: &mut Compiler,
    dst: u16,
    object_reg: u16,
    name: &str,
    span: (u32, u32),
) {
    let key_idx = cx.intern_string_constant(name);
    let present = emit_has_property(cx, object_reg, key_idx, span);
    let missing = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(present), span);
    MemberReference::Named(object_reg, key_idx).load(cx, dst, span);
    let done = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch_to_here(missing);
    if cx.is_strict {
        cx.emit_throw_error(
            otter_bytecode::ErrorKind::ReferenceError,
            &format!("{name} is not defined"),
            span,
        );
    } else {
        cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span);
    }
    cx.patch_branch_to_here(done);
}

/// §9.1.1.2.5 SetMutableBinding through a `with` object environment —
/// HasProperty runs unconditionally (observable trap order); a
/// vanished binding throws ReferenceError only in strict code, and
/// the Set proceeds either way.
pub(crate) fn emit_with_set_mutable_binding(
    cx: &mut Compiler,
    object_reg: u16,
    name: &str,
    value_reg: u16,
    span: (u32, u32),
) {
    let key_idx = cx.intern_string_constant(name);
    let present = emit_has_property(cx, object_reg, key_idx, span);
    if cx.is_strict {
        let ok = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(present), span);
        cx.emit_throw_error(
            otter_bytecode::ErrorKind::ReferenceError,
            &format!("{name} is not defined"),
            span,
        );
        cx.patch_branch_to_here(ok);
    }
    MemberReference::Named(object_reg, key_idx).store(cx, value_reg, span);
}

/// HasBinding, GetBindingValue and SetMutableBinding each perform their
/// own observable HasProperty operation on a proxy.
fn emit_has_property(cx: &mut Compiler, object_reg: u16, key_idx: u32, span: (u32, u32)) -> u16 {
    let key_reg = cx.alloc_scratch();
    cx.emit(
        Op::LoadString,
        [Operand::Register(key_reg), Operand::ConstIndex(key_idx)],
        span,
    );
    let present = cx.alloc_scratch();
    cx.emit(
        Op::HasProperty,
        [
            Operand::Register(present),
            Operand::Register(key_reg),
            Operand::Register(object_reg),
        ],
        span,
    );
    present
}
