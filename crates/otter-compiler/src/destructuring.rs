//! Destructuring declaration and assignment lowering helpers.
//!
//! # Contents
//! - default application
//! - declaration initialization and prepared var references
//! - array iterator destructuring
//! - shared object key preparation, extraction and rest exclusions
//!
//! # Invariants
//! - A var leaf selects its reference before extracting its value. A lexical
//!   or parameter leaf initializes the binding declared in its own scope.
//! - Nested patterns begin only after their source value and default are ready.
//!
//! # See also
//! - `assignment` for assignment targets

use crate::assignment_reference::{
    IdentifierUse, prepare_identifier_target, store_prepared_identifier,
};
use crate::value_list::emit_array;
use crate::*;
use oxc_ast::ast::BindingPattern;

/// Replace a private extraction or argument register only for strict undefined.
/// Both assignment and binding defaults perform NamedEvaluation here.
pub(crate) fn apply_default_into_with_name(
    parent: &mut Compiler,
    value_reg: u16,
    default_expr: &Expression<'_>,
    inferred_name: Option<&str>,
    span: (u32, u32),
) -> Result<(), CompileError> {
    let undef_reg = parent.alloc_scratch();
    parent.emit(Op::LoadUndefined, [Operand::Register(undef_reg)], span);
    let cond_reg = parent.alloc_scratch();
    parent.emit(
        Op::Equal,
        [
            Operand::Register(cond_reg),
            Operand::Register(value_reg),
            Operand::Register(undef_reg),
        ],
        span,
    );
    // If the slot is **not** undefined, skip the default
    // evaluation entirely so the user's expression doesn't fire on
    // the common path.
    let skip_default = parent.emit_branch_placeholder(Op::JumpIfFalse, Some(cond_reg), span);
    crate::expr::compile_expr_to(parent, default_expr, inferred_name, Some(value_reg), span)?;
    parent.patch_branch_to_here(skip_default);
    Ok(())
}

pub(crate) fn emit_require_object_coercible(
    parent: &mut Compiler,
    value_reg: u16,
    span: (u32, u32),
) {
    let jump_to_throw = parent.emit_branch_placeholder(Op::JumpIfNullish, Some(value_reg), span);
    let jump_to_body = parent.emit_branch_placeholder(Op::Jump, None, span);
    parent.patch_branch_to_here(jump_to_throw);
    parent.emit_throw_error(
        otter_bytecode::ErrorKind::TypeError,
        "Cannot destructure null or undefined",
        span,
    );
    parent.patch_branch_to_here(jump_to_body);
}

/// A var declaration performs PutValue. All other declarations, including
/// parameters and catch bindings, initialize their own predeclared storage.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingMode {
    Var,
    Initialize,
}

/// Bind a value that has already been obtained, e.g. by a loop or a catch.
pub(crate) fn bind_pattern(
    cx: &mut Compiler,
    pattern: &BindingPattern<'_>,
    mode: BindingMode,
    value: u16,
    span: (u32, u32),
) -> Result<(), CompileError> {
    bind_element(cx, pattern, mode, span, |_, _| Ok(value))
}

/// Evaluate the source between ResolveBinding and PutValue (§14.3). Only a
/// plain identifier has a reference at this point. For nested patterns the
/// reference is prepared separately for each later extraction.
pub(crate) fn bind_element(
    cx: &mut Compiler,
    pattern: &BindingPattern<'_>,
    mode: BindingMode,
    span: (u32, u32),
    read: impl FnOnce(&mut Compiler, Option<u16>) -> Result<u16, CompileError>,
) -> Result<(), CompileError> {
    let (pattern, default) = match pattern {
        BindingPattern::AssignmentPattern(d) => (&d.left, Some(d)),
        _ => (pattern, None),
    };
    let name = match pattern {
        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
        _ => None,
    };
    let target = match (mode, name) {
        (BindingMode::Var, Some(name)) => Some(prepare_identifier_target(
            cx,
            name.to_owned(),
            IdentifierUse::Var,
            span,
        )?),
        _ => None,
    };
    let local = if mode == BindingMode::Initialize {
        name.and_then(|name| cx.lookup_in_current_scope(name))
    } else {
        None
    };
    let destination = match (&target, local) {
        (Some(target), _) if target.with_ref.is_none() && !cx.in_protected_range() => {
            cx.plain_register_binding(&target.reference)
        }
        (
            _,
            Some(BindingInfo {
                storage: BindingStorage::Register { reg },
                ..
            }),
        ) => Some(reg),
        _ => None,
    };
    let value = read(cx, destination)?;
    if let Some(default) = default {
        apply_default_into_with_name(
            cx,
            value,
            &default.right,
            name,
            (default.span.start, default.span.end),
        )?;
    }
    match pattern {
        BindingPattern::BindingIdentifier(id) => {
            let name = id.name.as_str();
            if let Some(target) = target {
                store_prepared_identifier(cx, target, value, span);
            } else if let Some(info) = local {
                cx.emit_store_storage(value, info.storage, span);
                cx.mark_initialized(name);
                cx.emit_module_export_mirror(name, value, span);
            } else if cx.stack.len() == 1
                && cx.scopes.len() == 1
                && cx.script_global_lexicals.contains(name)
            {
                let index = cx.intern_string_constant(name);
                cx.emit(
                    Op::InitGlobalLex,
                    [Operand::Register(value), Operand::ConstIndex(index)],
                    span,
                );
            } else {
                return Err(CompileError::Unsupported {
                    node: format!("missing declaration for `{name}`"),
                    span,
                });
            }
            Ok(())
        }
        BindingPattern::ArrayPattern(array) => bind_array(cx, value, array, span, mode),
        BindingPattern::ObjectPattern(object) => bind_object(cx, value, object, span, mode),
        BindingPattern::AssignmentPattern(_) => unreachable!("defaults wrap a non-default binding"),
    }
}

/// Arrays share one iterator lifetime for assignment and binding. An element
/// prepares its target before the step. Elisions only step. A rest drains
/// the iterator, otherwise a non-exhausted iterator must be closed.
pub(crate) fn with_array_iterator<T>(
    cx: &mut Compiler,
    source: u16,
    elements: &[Option<T>],
    span: (u32, u32),
    element: impl Fn(&mut Compiler, &T, u16, u16) -> Result<(), CompileError>,
    rest: impl FnOnce(&mut Compiler, u16) -> Result<bool, CompileError>,
) -> Result<(), CompileError> {
    let iterator = cx.alloc_iterator_record();
    cx.emit(
        Op::GetIterator,
        [Operand::Register(iterator), Operand::Register(source)],
        span,
    );
    let exc_reg = cx.alloc_scratch();
    cx.enter_iterator_scope(iterator, false);
    let start = cx.next_pc();
    let done = cx.alloc_scratch();
    let result = (|| {
        for item in elements {
            if let Some(item) = item {
                element(cx, item, iterator, done)?;
            } else {
                pattern_next(cx, iterator, done, span);
            }
        }
        rest(cx, iterator)
    })();
    let landing = cx.protect(start, exc_reg);
    let drained = match result {
        Ok(drained) => drained,
        Err(error) => {
            cx.control.pop();
            return Err(error);
        }
    };
    if !drained {
        let skip_close = (!elements.is_empty())
            .then(|| cx.emit_branch_placeholder(Op::JumpIfTrue, Some(done), span));
        cx.emit_iterator_close(iterator, otter_bytecode::IteratorCloseMode::Normal, span);
        if let Some(skip) = skip_close {
            cx.patch_branch_to_here(skip);
        }
    }
    let after = cx.emit_branch_placeholder(Op::Jump, None, span);
    if let Some(landing) = landing {
        cx.patch_handler_to_here(landing);
        cx.emit_iterator_close(iterator, otter_bytecode::IteratorCloseMode::Throw, span);
        cx.emit(Op::Throw, [Operand::Register(exc_reg)], span);
    }
    cx.leave_iterator_scope(span);
    cx.patch_branch_to_here(after);
    Ok(())
}

/// A single iterator step for a binding, assignment, elision or rest.
pub(crate) fn pattern_next(cx: &mut Compiler, iterator: u16, done: u16, span: (u32, u32)) -> u16 {
    let value = cx.alloc_scratch();
    cx.emit(
        Op::IteratorNext,
        [
            Operand::Register(value),
            Operand::Register(done),
            Operand::Register(iterator),
        ],
        span,
    );
    value
}

pub(crate) fn collect_array_rest(cx: &mut Compiler, iterator: u16, span: (u32, u32)) -> u16 {
    let array = emit_array(cx, &Default::default(), span);
    let done = cx.alloc_scratch();
    let start = cx.next_pc();
    let value = pattern_next(cx, iterator, done, span);
    let exit = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(done), span);
    cx.emit(
        Op::ArrayPush,
        [Operand::Register(array), Operand::Register(value)],
        span,
    );
    let back = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch(back, start);
    cx.patch_branch_to_here(exit);
    array
}

fn bind_array(
    cx: &mut Compiler,
    src: u16,
    pattern: &oxc_ast::ast::ArrayPattern<'_>,
    span: (u32, u32),
    mode: BindingMode,
) -> Result<(), CompileError> {
    with_array_iterator(
        cx,
        src,
        &pattern.elements,
        span,
        |cx, element, iterator, done| {
            bind_element(cx, element, mode, span, |cx, _| {
                Ok(pattern_next(cx, iterator, done, span))
            })
        },
        |cx, iterator| {
            if let Some(rest) = &pattern.rest {
                bind_element(cx, &rest.argument, mode, span, |cx, _| {
                    Ok(collect_array_rest(cx, iterator, span))
                })?;
            }
            Ok(pattern.rest.is_some())
        },
    )
}

/// Object patterns evaluate the key before resolving the destination
/// reference and perform GetV only after resolving it.
#[derive(Clone, Copy)]
pub(crate) enum PatternKey {
    Named(u32),
    Computed(u16),
}

impl PatternKey {
    pub(crate) fn prepare(
        cx: &mut Compiler,
        key: &oxc_ast::ast::PropertyKey<'_>,
        computed: bool,
        span: (u32, u32),
    ) -> Result<Self, CompileError> {
        use oxc_ast::ast::PropertyKey;
        if !computed {
            let name = match key {
                PropertyKey::StaticIdentifier(id) => {
                    Some(cx.intern_string_constant(id.name.as_str()))
                }
                PropertyKey::StringLiteral(lit) => {
                    lit.value.as_str().map(|s| cx.intern_string_constant(s))
                }
                PropertyKey::NumericLiteral(lit) => numeric_literal_to_property_key(lit.value)
                    .map(|s| cx.intern_string_constant(&s)),
                _ => None,
            };
            if let Some(name) = name {
                return Ok(Self::Named(name));
            }
        }
        // Preserve lone surrogates. VM coercion also owns the spelling of
        // non-integral numbers and BigInt literals of every radix.
        let raw = compile_expr_as_property_key(cx, key, span)?;
        let key = cx.alloc_scratch();
        cx.emit(
            Op::ToPropertyKey,
            [Operand::Register(key), Operand::Register(raw)],
            span,
        );
        Ok(Self::Computed(key))
    }
}

/// Only rest patterns retain exclusions. One key travels in its own
/// register. Multiple keys populate a private list in evaluation order.
pub(crate) enum RestKeys {
    Unused,
    Empty,
    One(u16),
    List(u16),
}

impl RestKeys {
    pub(crate) fn new(rest: bool) -> Self {
        if rest { Self::Empty } else { Self::Unused }
    }

    pub(crate) fn read(
        &mut self,
        cx: &mut Compiler,
        key: PatternKey,
        src: u16,
        dst: u16,
        span: (u32, u32),
    ) {
        match key {
            PatternKey::Named(id) => MemberReference::Named(src, id),
            PatternKey::Computed(reg) => MemberReference::Computed(src, reg),
        }
        .load(cx, dst, span);
        if matches!(self, Self::Unused) {
            return;
        }
        let register = match key {
            PatternKey::Computed(reg) => reg,
            PatternKey::Named(id) => {
                let reg = cx.alloc_scratch();
                cx.emit(
                    Op::LoadString,
                    [Operand::Register(reg), Operand::ConstIndex(id)],
                    span,
                );
                reg
            }
        };
        match *self {
            Self::Empty => *self = Self::One(register),
            Self::One(first) => {
                *self = Self::List(emit_array(
                    cx,
                    &[first, register].into_iter().collect(),
                    span,
                ))
            }
            Self::List(list) => cx.emit(
                Op::ArrayPush,
                [Operand::Register(list), Operand::Register(register)],
                span,
            ),
            Self::Unused => unreachable!(),
        }
    }

    pub(crate) fn copy(self, cx: &mut Compiler, src: u16, span: (u32, u32)) -> u16 {
        let target = cx.alloc_scratch();
        cx.emit(Op::NewObject, [Operand::Register(target)], span);
        let excluded = match self {
            Self::Unused => unreachable!(),
            Self::Empty => None,
            Self::One(reg) | Self::List(reg) => Some(reg),
        };
        cx.emit_copy_data_properties(target, src, excluded, span);
        target
    }
}

fn bind_object(
    cx: &mut Compiler,
    src: u16,
    pattern: &oxc_ast::ast::ObjectPattern<'_>,
    span: (u32, u32),
    mode: BindingMode,
) -> Result<(), CompileError> {
    emit_require_object_coercible(cx, src, span);
    let mut keys = RestKeys::new(pattern.rest.is_some());
    for prop in &pattern.properties {
        let span = (prop.span.start, prop.span.end);
        let key = PatternKey::prepare(cx, &prop.key, prop.computed, span)?;
        bind_element(cx, &prop.value, mode, span, |cx, _| {
            let value = cx.alloc_scratch();
            keys.read(cx, key, src, value, span);
            Ok(value)
        })?;
    }
    if let Some(rest) = &pattern.rest {
        bind_element(cx, &rest.argument, mode, span, |cx, _| {
            Ok(keys.copy(cx, src, span))
        })?;
    }
    Ok(())
}
