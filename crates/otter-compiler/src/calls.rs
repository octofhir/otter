//! Call-expression and spread-call lowering helpers.
//!
//! # Contents
//! - Shared reference evaluation for method calls, spread calls and template tags.
//! - Ordinary, optional, spread and tail calls share reference and argument evaluation.
//! - Function method fast paths
//! - Intrinsic identity checks for syntactically direct eval
//!
//! # Invariants
//! - Callee lookup precedes observable argument evaluation. Fused calls require
//!   a proof that argument reads and nonthrowing operations commute with it.
//! - Direct eval inherits the current frame's lexical super binding.
//! - Argument registers are emitted in source order.
//! - Mutable builtin names use the same resolution as ordinary callables.
//!
//! # See also
//! - `chain`, `value_list` and environment-aware identifier lowering

use crate::expr::compile_operand;
use crate::expr::member::{MemberUse, compile_member};
use crate::value_list::{ValueList, compile_arguments};
use crate::*;
use otter_bytecode::opcode_schema::MAX_VARIADIC_REGISTERS;

#[cfg(test)]
#[path = "calls_tests.rs"]
mod tests;

/// Lower calls with their resolved callable, receiver and evaluated arguments.
///
/// A static method uses the fused [`Op::CallMethodValue`] only when its
/// arguments commute with lookup. Other members load the callable first and
/// use [`Op::CallWithThis`]. Free calls use [`Op::Call`]. A proved forwarding
/// shape retains the live `apply` lookup and the existing argument-frame path.
pub(crate) fn compile_call(
    cx: &mut Compiler,
    call: &oxc_ast::ast::CallExpression<'_>,
    tail: bool,
    mut exits: Option<&mut Vec<u32>>,
) -> Result<u16, CompileError> {
    let span = (call.span.start, call.span.end);
    // Callee + argument temps are dead once the call opcode has read
    // them into the callee frame (the destination is written only on
    // return). Reuse them after both branches of any reference lookup join.
    let call_mark = cx.scratch;
    let callee = unwrap_ts_expr(&call.callee);
    if matches!(callee, Expression::Super(_)) {
        return crate::expr::construct::compile_super_call(cx, Some(&call.arguments), span);
    }
    // `import.meta.resolve(specifier)` — sync URL join against the
    // active module's URL. HTML spec returns a string; foundation
    // matches that shape via `Op::ImportMetaResolve`.
    // <https://html.spec.whatwg.org/multipage/webappapis.html#hostmetagetimportmetaproperties>
    if !call.optional
        && let Expression::StaticMemberExpression(member) = callee
        && !member.optional
        && let Expression::ImportMeta(_) = &member.object
        && member.property.name.as_str() == "resolve"
    {
        if call.arguments.len() != 1 {
            return Err(CompileError::Unsupported {
                node: format!("import.meta.resolve/{}", call.arguments.len()),
                span,
            });
        }
        let arg = call.arguments[0]
            .as_expression()
            .ok_or(CompileError::Unsupported {
                node: "import.meta.resolve: spread argument".to_string(),
                span,
            })?;
        let spec_reg = compile_expr(cx, arg, span)?;
        let dst = cx.alloc_scratch();
        cx.emit(
            Op::ImportMetaResolve,
            [Operand::Register(dst), Operand::Register(spec_reg)],
            span,
        );
        return Ok(dst);
    }
    let forward = if cx.arguments_forward_only {
        forwarded_apply(call)
    } else {
        None
    };
    if forward.is_none() && exits.is_none() && call.arguments.len() <= MAX_VARIADIC_REGISTERS {
        let named = match callee {
            Expression::StaticMemberExpression(m) if !matches!(m.object, Expression::Super(_)) => {
                Some((&m.object, m.property.name.as_str()))
            }
            Expression::ComputedMemberExpression(m)
                if !matches!(m.object, Expression::Super(_)) =>
            {
                match unwrap_ts_expr(&m.expression) {
                    Expression::StringLiteral(lit) => {
                        lit.value.as_str().map(|name| (&m.object, name))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some((base, name)) = named
            && call_arguments_commute_with_method_lookup(cx, &call.arguments)
        {
            let receiver = compile_operand(cx, base, Some(call.span.end), span)?;
            let name = cx.intern_string_constant(name);
            let ValueList::Dense(args) = compile_arguments(cx, &call.arguments, span)? else {
                unreachable!("method admission excludes spreads and wide argument lists")
            };
            cx.reset_scratch(call_mark);
            let dst = cx.alloc_scratch();
            cx.emit_variadic(
                Op::CallMethodValue,
                &[
                    Operand::Register(dst),
                    Operand::Register(receiver),
                    Operand::ConstIndex(name),
                ],
                &args,
                span,
            );
            return Ok(dst);
        }
    }

    let (function, receiver) = compile_call_reference(cx, callee, span, exits.as_deref_mut())?;
    if call.optional {
        exits
            .expect("optional call inside chain")
            .push(cx.emit_branch_placeholder(Op::JumpIfNullish, Some(function), span));
    }

    if let Some(this_argument) = forward {
        return compile_forwarded_apply(
            cx,
            function,
            receiver.expect("apply member"),
            this_argument,
            span,
        );
    }
    let args = compile_arguments(cx, &call.arguments, span)?;
    // The reference and argument effects precede the identity test. An
    // optional call of eval is indirect even when its target is intrinsic.
    let direct = if is_direct_eval(callee, call.optional) {
        let is_eval = cx.alloc_scratch();
        cx.emit(
            Op::IsEvalIntrinsic,
            [Operand::Register(is_eval), Operand::Register(function)],
            span,
        );
        Some(cx.emit_branch_placeholder(Op::JumpIfTrue, Some(is_eval), span))
    } else {
        None
    };
    // The direct branch still needs the argument registers when the
    // ordinary call has been emitted.
    let mark = if direct.is_some() {
        cx.scratch
    } else {
        call_mark
    };
    let dst = emit_loaded_call(cx, mark, function, receiver, &args, tail, span);
    if let Some(direct) = direct {
        let done = cx.emit_branch_placeholder(Op::Jump, None, span);
        cx.patch_branch_to_here(direct);
        let source = eval_source(cx, &args, span);
        emit_direct_eval(cx, dst, source, span);
        cx.patch_branch_to_here(done);
    }
    Ok(dst)
}

/// Evaluate the callable before the arguments and preserve its Reference
/// base. The same rule applies to a tag and to a call with spread arguments.
pub(crate) fn compile_call_reference(
    cx: &mut Compiler,
    callee: &Expression<'_>,
    span: (u32, u32),
    exits: Option<&mut Vec<u32>>,
) -> Result<(u16, Option<u16>), CompileError> {
    let usage = MemberUse::Callee(span.1);
    if let Expression::ChainExpression(chain) = callee {
        return compile_chain(cx, chain, usage);
    }
    if let Some(member) = callee.as_member_expression() {
        return compile_member(cx, member, usage, exits);
    }
    if let Expression::CallExpression(call) = callee
        && let Some(exits) = exits
    {
        return Ok((compile_call(cx, call, false, Some(exits))?, None));
    }
    if let Expression::Identifier(id) = callee
        && cx.has_with
    {
        return crate::expr::identifier::compile_identifier_reference(
            cx,
            id.name.as_str(),
            false,
            span,
        );
    }
    Ok((compile_operand(cx, callee, Some(span.1), span)?, None))
}

/// End a call once the callable, its receiver and all arguments are live.
/// Only positional free calls have a tail encoding. Array transport needs
/// an explicit undefined receiver even for free calls.
pub(crate) fn emit_loaded_call(
    cx: &mut Compiler,
    mark: u16,
    function: u16,
    receiver: Option<u16>,
    args: &ValueList,
    tail: bool,
    span: (u32, u32),
) -> u16 {
    let args = match args {
        ValueList::Dense(args) => args,
        ValueList::Array(array) => {
            let receiver = receiver.unwrap_or_else(|| {
                let reg = cx.alloc_scratch();
                cx.emit(Op::LoadUndefined, [Operand::Register(reg)], span);
                reg
            });
            cx.reset_scratch(mark);
            let dst = cx.alloc_scratch();
            cx.emit(
                Op::CallSpread,
                [
                    Operand::Register(dst),
                    Operand::Register(function),
                    Operand::Register(receiver),
                    Operand::Register(*array),
                ],
                span,
            );
            return dst;
        }
    };
    cx.reset_scratch(mark);
    let dst = cx.alloc_scratch();
    if let Some(receiver) = receiver {
        cx.emit_variadic(
            Op::CallWithThis,
            &[
                Operand::Register(dst),
                Operand::Register(function),
                Operand::Register(receiver),
            ],
            args,
            span,
        );
    } else {
        let op = if tail { Op::TailCall } else { Op::Call };
        cx.emit_variadic(
            op,
            &[Operand::Register(dst), Operand::Register(function)],
            args,
            span,
        );
    }
    dst
}

/// Emit `Op::Eval` over the innermost context at the call site: the eval
/// body resolves names through that context chain.
fn emit_direct_eval(cx: &mut Compiler, dst: u16, src_reg: u16, span: (u32, u32)) {
    let flags = compute_eval_flags(cx);
    let ctx = cx.innermost_ctx();
    cx.emit_ctx(
        Op::Eval,
        [
            Operand::Register(dst),
            Operand::Register(src_reg),
            Operand::Register(0),
            Operand::Imm32(flags.bits()),
        ],
        2,
        ctx,
        span,
    );
}

fn compute_eval_flags(cx: &Compiler) -> otter_bytecode::EvalFlags {
    otter_bytecode::EvalFlags {
        forbid_var_arguments: cx.in_param_init && cx.binds_arguments,
        new_target_allowed: cx.new_target_allowed,
        in_class_field_initializer: cx.in_field_initializer,
        super_binding: cx.super_binding,
    }
}

/// Shared by capture and emission after erasing transparent TS wrappers.
/// Runtime identity with the intrinsic is still required.
pub(crate) fn is_direct_eval(callee: &Expression<'_>, optional: bool) -> bool {
    !optional && matches!(unwrap_ts_expr(callee), Expression::Identifier(id) if id.name == "eval")
}

/// Select the first actual only on the intrinsic branch.
fn eval_source(cx: &mut Compiler, args: &ValueList, span: (u32, u32)) -> u16 {
    if let ValueList::Dense(args) = args
        && let Some(first) = args.first()
    {
        return first;
    }
    let source = cx.alloc_scratch();
    cx.emit(Op::LoadUndefined, [Operand::Register(source)], span);
    if let ValueList::Array(array) = *args {
        // A missing first argument must never read Array.prototype[0].
        let index = cx.alloc_scratch();
        cx.emit_load_property(index, array, "length", span);
        let empty = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(index), span);
        cx.emit(
            Op::LoadInt32,
            [Operand::Register(index), Operand::Imm32(0)],
            span,
        );
        MemberReference::Public(array, MemberKey::Computed(index)).load(cx, source, span);
        cx.patch_branch_to_here(empty);
    }
    source
}

/// Match the exact reference that CallForwardArguments consumes. The
/// capture pass and call emitter must agree before omitting the object.
pub(crate) fn forwarded_apply<'r, 'a>(
    call: &'r oxc_ast::ast::CallExpression<'a>,
) -> Option<&'r Expression<'a>> {
    use oxc_ast::ast::Argument;
    let Expression::StaticMemberExpression(member) = &call.callee else {
        return None;
    };
    let [receiver, Argument::Identifier(list)] = call.arguments.as_slice() else {
        return None;
    };
    if call.optional
        || member.optional
        || matches!(member.object, Expression::Super(_))
        || member.property.name != "apply"
        || list.name != "arguments"
    {
        return None;
    }
    receiver.as_expression()
}

/// The method is already resolved before its receiver argument. The VM
/// materializes the arguments object if the method is not intrinsic apply.
fn compile_forwarded_apply(
    cx: &mut Compiler,
    method_reg: u16,
    receiver_reg: u16,
    this_argument: &Expression<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let this_reg = compile_expr(cx, this_argument, span)?;
    let dst = cx.alloc_scratch();
    // The mapped formals' context register; any register when none is
    // context-held.
    let mapped_ctx = cx.top_mut().mapped_arguments_ctx.unwrap_or(dst);
    cx.emit(
        Op::CallForwardArguments,
        [
            Operand::Register(dst),
            Operand::Register(method_reg),
            Operand::Register(receiver_reg),
            Operand::Register(this_reg),
            Operand::Register(mapped_ctx),
        ],
        span,
    );
    Ok(dst)
}

/// Prove that these arguments commute with the callee's property lookup.
///
/// The fused opcode reads its method after filling argument registers. Every
/// argument must be nonthrowing and independent of getter writes: an immutable
/// initialized binding or a private register suffices; mutable context slots,
/// dynamic lookup and coercion of unknown values do not.
fn call_arguments_commute_with_method_lookup(
    cx: &Compiler,
    args: &oxc_allocator::Vec<'_, oxc_ast::ast::Argument<'_>>,
) -> bool {
    args.iter().all(|arg| match arg {
        oxc_ast::ast::Argument::SpreadElement(_) => false,
        other => expression_commutes_with_method_lookup(cx, other.to_expression()),
    })
}

fn expression_commutes_with_method_lookup(cx: &Compiler, expr: &Expression<'_>) -> bool {
    use oxc_ast::ast::{ObjectPropertyKind, PropertyKey, UnaryOperator};

    match unwrap_ts_expr(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::ThisExpression(_) => {
            !cx.super_binding.allows_call()
                && cx.this_binding == crate::function_context::ThisBinding::Frame
        }
        Expression::Identifier(id) => binding_commutes_with_method_lookup(cx, id.name.as_str()),
        Expression::ParenthesizedExpression(p) => {
            expression_commutes_with_method_lookup(cx, &p.expression)
        }
        Expression::UnaryExpression(unary) => {
            expression_commutes_with_method_lookup(cx, &unary.argument)
                && match unary.operator {
                    UnaryOperator::Void | UnaryOperator::LogicalNot => true,
                    UnaryOperator::UnaryPlus => {
                        numeric_primitive_kind(&unary.argument)
                            == Some(NumericPrimitiveKind::Number)
                    }
                    UnaryOperator::UnaryNegation | UnaryOperator::BitwiseNot => {
                        numeric_primitive_kind(&unary.argument).is_some()
                    }
                    _ => false,
                }
        }
        // An array literal with no spread allocates and stores; an object
        // literal additionally needs every key settled at compile time,
        // since a computed key runs ToPropertyKey.
        Expression::ArrayExpression(array) => array.elements.iter().all(|element| match element {
            oxc_ast::ast::ArrayExpressionElement::SpreadElement(_) => false,
            oxc_ast::ast::ArrayExpressionElement::Elision(_) => true,
            other => other
                .as_expression()
                .is_some_and(|expr| expression_commutes_with_method_lookup(cx, expr)),
        }),
        Expression::ObjectExpression(object) => {
            object.properties.iter().all(|property| match property {
                ObjectPropertyKind::SpreadProperty(_) => false,
                ObjectPropertyKind::ObjectProperty(entry) => {
                    !entry.computed
                        && matches!(
                            entry.key,
                            PropertyKey::StaticIdentifier(_)
                                | PropertyKey::StringLiteral(_)
                                | PropertyKey::NumericLiteral(_)
                        )
                        && expression_commutes_with_method_lookup(cx, &entry.value)
                }
            })
        }
        _ => false,
    }
}

/// A getter cannot mutate an initialized immutable binding or an unexposed
/// register. Capture, direct eval and mapped arguments move mutable bindings
/// into context slots; legacy function arguments expose a snapshot instead.
fn binding_commutes_with_method_lookup(cx: &Compiler, name: &str) -> bool {
    use crate::compiler::{Access, ScopeLocation};

    if cx.has_with {
        return false;
    }
    let Some(resolved) = cx.resolve_name(name) else {
        return false;
    };
    let info = resolved.info;
    if resolved.lookup.is_some() || !info.initialized || info.fn_self_name {
        return false;
    }
    let may_be_uninitialized = match resolved.location {
        ScopeLocation::Frame { frame, scope } => {
            cx.stack[frame].own_access_needs_check(&info, scope)
        }
        // A descriptor names the cell but carries no current-value proof.
        ScopeLocation::Chain { .. } => info.kind.initial_hole(),
    };
    if may_be_uninitialized {
        return false;
    }
    info.is_const
        || (resolved.access == Access::Own
            && matches!(info.storage, BindingStorage::Register { .. })
            && !cx.name_needs_slot(name)
            && !cx.contains_direct_eval)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NumericPrimitiveKind {
    Number,
    BigInt,
}

/// Static value-kind proof only; advisory type annotations cannot establish
/// that numeric coercion skips user code or avoids the BigInt unary-plus throw.
fn numeric_primitive_kind(expr: &Expression<'_>) -> Option<NumericPrimitiveKind> {
    use oxc_ast::ast::UnaryOperator;

    match unwrap_ts_expr(expr) {
        Expression::NumericLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_) => Some(NumericPrimitiveKind::Number),
        Expression::BigIntLiteral(_) => Some(NumericPrimitiveKind::BigInt),
        Expression::ParenthesizedExpression(p) => numeric_primitive_kind(&p.expression),
        Expression::UnaryExpression(unary) => match unary.operator {
            UnaryOperator::Void | UnaryOperator::LogicalNot => Some(NumericPrimitiveKind::Number),
            UnaryOperator::UnaryNegation | UnaryOperator::BitwiseNot => {
                numeric_primitive_kind(&unary.argument)
            }
            UnaryOperator::UnaryPlus => numeric_primitive_kind(&unary.argument)
                .filter(|kind| *kind == NumericPrimitiveKind::Number),
            _ => None,
        },
        _ => None,
    }
}
