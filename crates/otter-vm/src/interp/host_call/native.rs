//! Execute a native call or constructor on the published host frame.
//!
//! # Contents
//! - Run the selected native body for a function or an internal method.
//! - Prepare ordinary receivers and invoke the body in its creation realm.
//! - Forward call and apply through a single trampoline child request.
//!
//! # Invariants
//! The frame owns all actuals. Reload its fields after observable prototype
//! and argument reads. No register, heap borrow or copied GC value survives
//! those reads. Only the body and error projection enter the native realm.
//!
//! # See also
//! [super::host_call_entry] owns host resumption. [crate::forward_arguments]
//! owns list construction and the mapped arguments contract.

#![forbid(unsafe_code)]

use super::{
    CallerContext, HOST_FORWARD_CHILD, HostStep, HostTurn, JitCtx, finish_native_pair,
    finish_vm_error, request_child,
};
use crate::{
    CommittedValueError, Interpreter, NativeCallInfo, NativeCtx, NativeFunction, Value,
    ValueWindow, VmError,
    native_abi::NativeResultPair,
    native_function::{NativeCallTarget, VmIntrinsicFunction as Intrinsic},
    runtime_cx::{NativeContext, RuntimeTurn},
};
use CommittedValueError::{Fatal, JavaScript};

pub(super) fn enter(
    turn: &mut HostTurn<'_>,
    ctx: &mut JitCtx,
    mut native: NativeFunction,
) -> Result<HostStep, CommittedValueError> {
    let construct = turn.is_construct();
    let info = if construct {
        turn.vm.record_runtime_construct_call().map_err(Fatal)?;
        let (receiver, fallback) = if native.takes_ordinary_receiver(&turn.vm.gc_heap) {
            let fallback = prepare_receiver(turn, native)?;
            native = turn
                .frame()
                .self_value()
                .native_for_construct(&turn.vm.gc_heap)
                .ok_or(Fatal(VmError::InvalidOperand))?;
            (turn.frame().this_value(), fallback)
        } else {
            (Value::UNDEFINED, false)
        };
        let target = turn.frame().new_target();
        let same = target
            .as_native_function()
            .is_some_and(|t| t.ptr_eq(&native));
        NativeCallInfo::construct_with_receiver(receiver, Some(target), fallback, same)
    } else {
        NativeCallInfo::call(turn.frame().this_value())
    };

    let call = native.call_target(&turn.vm.gc_heap);
    match call {
        NativeCallTarget::VmIntrinsic(
            intrinsic @ (Intrinsic::FunctionPrototypeCall
            | Intrinsic::FunctionPrototypeApply
            | Intrinsic::ReflectApply),
        ) if !construct => return forward(turn, ctx, intrinsic),
        NativeCallTarget::VmIntrinsic(_) if !construct => {}
        _ => turn.vm.record_runtime_native_call().map_err(Fatal)?,
    }
    let realm = turn.vm.native_target_realm_global(&native);
    let caller = CallerContext::new(turn);
    let args = ValueWindow::from_cells(turn.actuals);
    let (vm, stack) = (&mut *turn.vm, &mut *turn.stack);
    let invoke = |vm: &mut Interpreter| {
        if !construct && let NativeCallTarget::VmIntrinsic(intrinsic) = call {
            let context = caller.get(vm).ok_or(VmError::InvalidOperand)?;
            if !stack.is_runtime_rooted_by(vm) {
                return Err(VmError::InvalidOperand);
            }
            let receiver = info.receiver();
            let result = match intrinsic {
                Intrinsic::FunctionPrototypeSymbolHasInstance => vm
                    .ordinary_has_instance(stack, context, &receiver, &args.argument(0))
                    .map(Value::boolean),
                Intrinsic::FunctionPrototypeBind | Intrinsic::FunctionPrototypeToString
                    if !vm.is_callable_runtime(&receiver) =>
                {
                    Err(JavaScript(VmError::NotCallable))
                }
                Intrinsic::FunctionPrototypeBind => {
                    vm.bind_function(stack, context, receiver, args)
                }
                Intrinsic::FunctionPrototypeToString => vm.function_to_string(context, receiver),
                _ => return Err(VmError::InvalidOperand),
            };
            return Ok(HostStep::Complete(match result {
                Ok(value) => NativeResultPair::success(value),
                Err(error) => finish_vm_error(vm, stack, Some(context), ctx, error),
            }));
        }

        let result = vm.with_native_info(info, |vm, info| {
            let runtime = RuntimeTurn::from_rooted_parts(vm, stack);
            let mut native_ctx =
                NativeCtx::with_native_context(runtime, info, NativeContext::Caller(&caller));
            let result = call.invoke(&mut native_ctx, args)?;
            if construct {
                // An exotic result takes its implicit prototype from this realm.
                vm.register_exotic_realm_proto(&result);
                if !result.is_object_type() {
                    return Ok(info.receiver());
                }
            }
            Ok(result)
        });
        let context = if result.is_err() {
            caller.get(vm)
        } else {
            None
        };
        Ok(HostStep::Complete(finish_native_pair(
            vm, stack, context, ctx, result,
        )))
    };
    match realm {
        Some(global) => vm.with_host_realm_global(global, invoke),
        None => invoke(vm),
    }
    .map_err(Fatal)
}

/// Publish the ordinary receiver before any further work. Only a scalar
/// default-prototype choice survives Get(new.target, "prototype").
fn prepare_receiver(
    turn: &mut HostTurn<'_>,
    native: NativeFunction,
) -> Result<bool, CommittedValueError> {
    let context = turn.context.ok_or(Fatal(VmError::InvalidOperand))?;
    let date = native.name_is(&turn.vm.gc_heap, "Date");
    let target = turn.frame().new_target();
    let proto = turn
        .vm
        .construct_prototype_for_callee(turn.stack, context, &target)?;
    let fallback = proto.is_none() && !date;
    let proto = match proto {
        Some(proto) => proto,
        None => turn
            .vm
            .constructor_prototype_value(if date { "Date" } else { "Object" })
            .map_err(Fatal)?,
    };
    let receiver = turn
        .vm
        .with_allocation_roots(turn.stack, |vm| vm.alloc_object_with_prototype(proto))
        .map_err(JavaScript)?;
    turn.frame_mut().set_this_value(Value::object(receiver));
    Ok(fallback)
}

/// §20.2.3.1, §20.2.3.3 and §28.1.1. Check the target before reading
/// the list. Only apply can run getters, so reload the target afterwards.
fn forward(
    turn: &mut HostTurn<'_>,
    ctx: &mut JitCtx,
    intrinsic: Intrinsic,
) -> Result<HostStep, CommittedValueError> {
    let actuals = ValueWindow::from_cells(turn.actuals);
    let reflect = intrinsic == Intrinsic::ReflectApply;
    let target = |turn: &HostTurn<'_>| {
        if reflect {
            actuals.argument(0)
        } else {
            turn.frame().this_value()
        }
    };
    if !turn.vm.is_callable_runtime(&target(turn)) {
        return Err(JavaScript(VmError::NotCallable));
    }
    let offset = usize::from(reflect);
    let (arguments, count) = if intrinsic == Intrinsic::FunctionPrototypeCall {
        let rest = turn.actuals.get(1..).unwrap_or_default();
        (rest.as_ptr().cast(), rest.len() as u32)
    } else {
        let list = actuals.argument(offset + 1);
        if reflect && !list.is_object_type() {
            return Err(JavaScript(turn.vm.err_type(
                "Reflect.apply: the argument list is not an object".into(),
            )));
        }
        if list.is_nullish() {
            (turn.actuals.as_ptr().cast(), 0)
        } else {
            let caller = CallerContext::new(turn);
            turn.vm
                .with_array_like(
                    turn.stack,
                    NativeContext::Caller(&caller),
                    list,
                    |stack, values| stack.stage_arguments(values),
                )?
                .ok_or(Fatal(VmError::InvalidOperand))?
        }
    };
    Ok(request_child(
        ctx,
        turn,
        target(turn),
        actuals.argument(offset),
        None,
        (arguments, count),
        HOST_FORWARD_CHILD,
    ))
}
