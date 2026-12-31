//! Escape proof for activation-local arguments reads after AST lowering.
//!
//! # Contents
//! - `ArgumentsReadPlan` identifies the one allocation and its scalar consumers.
//! - One forward data-flow analysis checks uses while propagating copies.
//!   A shared output row feeds every normal successor of an instruction.
//!
//! # Invariants
//! - Every possible use of the arguments identity is checked, including aliases.
//! - A join with an ordinary value cannot become an activation argument read.
//!   Input bits only accumulate, so an escaping or ambiguous use can reject
//!   the plan as soon as it appears, even before a loop reaches a fixed point.
//! - A covered instruction may throw before or after its writes, so each
//!   exception edge carries the join of both states, with the handler's
//!   exception register ordinary.
//! - Unsupported control flow or an escaping use retains ordinary construction.
//! - A closure-context operand still holds its placeholder register until
//!   `Compiler::finish_body` routes it to a fresh register, so it is
//!   never a use of the arguments identity.
//! - Mapped indexed reads keep the parameter context live through a cold miss.
//! - Dead identities disappear together with their copies. BodyLayout remaps
//!   all branches and PC metadata before closure registers are assigned.
//!
//! # See also
//! - `functions` owns AST lowering and eligibility for implicit arguments.
//! - `otter_bytecode::opcode_schema` owns register roles, including local indices.

use crate::body_layout::BodyLayout;
use crate::function_context::FunctionContext;
use std::collections::VecDeque;

use otter_bytecode::opcode_schema::{ControlFlow, SuccessorSpec, opcode_schema, operand_spec_at};
use otter_bytecode::{
    ArgumentReadSource, Constant, ExceptionHandler, FunctionCodeBuilder, Op, Operand,
};

const ORDINARY: u8 = 1;
const ARGUMENTS: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ArgumentsReadPlan(Vec<Action>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Keep,
    Remove,
    Length,
    Element,
}

fn register(operand: Operand) -> Option<usize> {
    match operand {
        Operand::Register(reg) => Some(usize::from(reg)),
        Operand::ConstIndex(_) | Operand::Imm32(_) => None,
    }
}

/// Prove that the implicit object is consumed only by copies, `.length` and
/// indexed reads. Eligibility for eval, parameter mapping and suspension is
/// checked by the function compiler before this pass.
pub(crate) fn analyze(
    code: &FunctionCodeBuilder,
    constants: &[Constant],
    registers: u16,
    closure_context_operands: &[(u32, usize)],
    handlers: &[ExceptionHandler],
) -> Option<ArgumentsReadPlan> {
    let width = usize::from(registers);
    let count = code.len();
    // Bound cold compiler memory for pathological generated functions.
    if count == 0 || width == 0 || count.checked_mul(width)? > 1_048_576 {
        return None;
    }
    let mut allocation = None;
    let mut successors = Vec::with_capacity(count);
    for (pc, inst) in code.iter().enumerate() {
        let op = inst.op;
        if op == Op::CollectArguments && allocation.replace(pc).is_some() {
            return None;
        }
        let schema = opcode_schema(op);
        if schema.control_flow == ControlFlow::Suspend || op == Op::Eval {
            return None;
        }
        // A branch and fallthrough are the most successors supported here.
        // Validate all edges, including unreachable ones, before relocation.
        let mut edges = [None; 2];
        for (i, successor) in schema.successor_shape.exact().iter().enumerate() {
            *edges.get_mut(i)? = match successor {
                SuccessorSpec::Fallthrough => (pc + 1 < count).then_some(pc + 1),
                SuccessorSpec::RelativeTarget { operand_index, .. } => {
                    let Operand::Imm32(delta) = code.operand(pc as u32, *operand_index)? else {
                        return None;
                    };
                    let target = (pc + 1).checked_add_signed(delta as isize)?;
                    if target >= count {
                        return None;
                    }
                    Some(target)
                }
                SuccessorSpec::FrameReturn => None,
            };
        }
        successors.push(edges);
    }
    for handler in handlers {
        if handler.target as usize >= count || usize::from(handler.exception) >= width {
            return None;
        }
    }
    let mut actions = vec![Action::Keep; count];
    actions[allocation?] = Action::Remove;
    let mut incoming = vec![0u8; count * width];
    incoming[..width].fill(ORDINARY);
    let mut output = vec![0; width];
    let mut thrown = Vec::with_capacity(if handlers.is_empty() { 0 } else { width });
    let mut queue = VecDeque::from([0usize]);
    let mut queued = vec![false; count];
    queued[0] = true;
    while let Some(pc) = queue.pop_front() {
        queued[pc] = false;
        let op = code.op(pc as u32)?;
        let state = &incoming[pc * width..(pc + 1) * width];
        output.copy_from_slice(state);
        for index in 0..code.operand_count(pc as u32)? {
            let access = operand_spec_at(op, index)?.register_access;
            if !access.reads() && !access.writes() {
                continue;
            }
            let start = register(code.operand(pc as u32, index)?)?;
            let range = start..start + usize::from(access.width());
            if access.writes() {
                output.get_mut(range.clone())?.fill(ORDINARY);
            }
            if !access.reads() || closure_context_operands.contains(&(pc as u32, index)) {
                continue;
            }
            let value = state.get(range)?.iter().fold(0, |all, value| all | value);
            if value & ARGUMENTS == 0 {
                continue;
            }
            if value != ARGUMENTS {
                return None;
            }
            actions[pc] = match (op, index) {
                (Op::Move, 1) => Action::Remove,
                (Op::LoadProperty, 1) => {
                    let Operand::ConstIndex(name) = code.operand(pc as u32, 2)? else {
                        return None;
                    };
                    if !matches!(constants.get(name as usize), Some(Constant::String { utf16 }) if utf16.iter().copied().eq("length".encode_utf16()))
                    {
                        return None;
                    }
                    Action::Length
                }
                (Op::LoadElement, 1) => Action::Element,
                _ => return None,
            };
        }
        if actions[pc] == Action::Remove {
            // CollectArguments and a proven copy both write the same identity.
            let dst = register(code.operand(pc as u32, 0)?)?;
            *output.get_mut(dst)? = ARGUMENTS;
        }

        let mut catches = handlers.iter().filter(|h| h.covers(pc as u32)).peekable();
        if catches.peek().is_some() {
            // Snapshot before a self-edge can change the incoming row.
            thrown.clear();
            thrown.extend(
                state
                    .iter()
                    .zip(&output)
                    .map(|(before, after)| before | after),
            );
        }
        let mut propagate = |next: usize, values: &[u8]| {
            let mut changed = false;
            for (before, after) in incoming[next * width..(next + 1) * width]
                .iter_mut()
                .zip(values)
            {
                let joined = *before | after;
                changed |= joined != *before;
                *before = joined;
            }
            if changed && !queued[next] {
                queue.push_back(next);
                queued[next] = true;
            }
        };
        for next in successors[pc].into_iter().flatten() {
            propagate(next, &output);
        }
        for handler in catches {
            let reg = usize::from(handler.exception);
            let saved = std::mem::replace(&mut thrown[reg], ORDINARY);
            propagate(handler.target as usize, &thrown);
            thrown[reg] = saved;
        }
    }
    Some(ArgumentsReadPlan(actions))
}

/// Once no operation can observe the implicit object, neither its creation
/// nor any copy of its identity needs a register write at execution time.
pub(crate) fn lower(
    function: &mut FunctionContext,
    ArgumentsReadPlan(actions): ArgumentsReadPlan,
    source: ArgumentReadSource,
) {
    let code = &mut function.code;
    // Patch the few scalar reads while computing old-to-new boundaries.
    // Each replacement is inline and has the original fallthrough successor.
    let layout = BodyLayout::new(actions.into_iter().enumerate().map(|(pc, action)| {
        let pc = pc as u32;
        match action {
            Action::Remove => return false,
            Action::Keep => return true,
            Action::Length => {
                let dst = code.operand(pc, 0).expect("length destination");
                assert!(code.replace(pc, Op::LoadArgumentsLength, &[dst]));
            }
            Action::Element => {
                let dst = code.operand(pc, 0).expect("element destination");
                let key = code.operand(pc, 2).expect("element key");
                let replaced = match source {
                    ArgumentReadSource::Actuals => {
                        code.replace(pc, Op::LoadArgumentsElement, &[dst, key])
                    }
                    ArgumentReadSource::Context(reg) => code.replace(
                        pc,
                        Op::LoadMappedArgument,
                        &[dst, key, Operand::Register(reg)],
                    ),
                };
                assert!(replaced);
            }
        }
        true
    }));
    layout.apply(function);
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::{Element, Keep, Length, Remove};
    use Operand::{ConstIndex as K, Imm32 as I, Register as R};

    fn body(instructions: &[(Op, &[Operand])]) -> FunctionCodeBuilder {
        let mut code = FunctionCodeBuilder::new();
        for (op, operands) in instructions {
            code.push(*op, operands);
        }
        code
    }

    #[test]
    fn follows_local_aliases_through_a_loop_and_register_reuse() {
        let code = body(&[
            (Op::CollectArguments, &[R(0), R(0)]),
            (Op::Move, &[R(1), R(0)]),
            (Op::Move, &[R(2), R(1)]),
            (Op::LoadProperty, &[R(2), R(2), K(0)]),
            (Op::Move, &[R(3), R(1)]),
            (Op::LoadElement, &[R(3), R(3), R(4)]),
            (Op::JumpIfTrue, &[I(-3), R(5)]),
            (Op::Return, &[R(3)]),
        ]);
        assert_eq!(
            analyze(
                &code,
                &[Constant::String {
                    utf16: "length".encode_utf16().collect()
                }],
                6,
                &[],
                &[]
            ),
            Some(ArgumentsReadPlan(vec![
                Remove, Remove, Remove, Length, Remove, Element, Keep, Keep
            ]))
        );
    }

    #[test]
    fn a_join_with_an_ordinary_receiver_keeps_the_object() {
        let code = body(&[
            (Op::CollectArguments, &[R(0), R(0)]),
            (Op::JumpIfTrue, &[I(1), R(1)]),
            (
                Op::LoadPrimitive,
                &otter_bytecode::PrimitiveLiteral::Null.operands(0),
            ),
            (Op::LoadProperty, &[R(2), R(0), K(0)]),
            (Op::Return, &[R(2)]),
        ]);
        assert!(
            analyze(
                &code,
                &[Constant::String {
                    utf16: "length".encode_utf16().collect()
                }],
                3,
                &[],
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn calls_captures_and_argument_keys_escape() {
        for (op, operands) in [
            (Op::Call, vec![R(2), R(1), K(1), R(0)]),
            (Op::StoreContextSlot, vec![R(0), R(1), I(0)]),
            (Op::LoadElement, vec![R(2), R(0), R(0)]),
            (Op::Return, vec![R(0)]),
        ] {
            let code = body(&[(Op::CollectArguments, &[R(0), R(0)]), (op, &operands)]);
            assert!(analyze(&code, &[], 3, &[], &[]).is_none(), "{op:?}");
        }
    }

    #[test]
    fn use_before_alias_initialization_is_not_a_virtual_receiver() {
        let code = body(&[
            (Op::CollectArguments, &[R(0), R(0)]),
            (Op::LoadProperty, &[R(2), R(1), K(0)]),
            (Op::Move, &[R(1), R(0)]),
            (Op::LoadProperty, &[R(2), R(1), K(0)]),
            (Op::Return, &[R(2)]),
        ]);
        let plan = analyze(
            &code,
            &[Constant::String {
                utf16: "length".encode_utf16().collect(),
            }],
            3,
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(plan.0, [Remove, Keep, Remove, Length, Keep]);
    }

    #[test]
    fn closure_context_placeholder_is_not_an_arguments_use() {
        // The closure-context operand of `LoadContextSlot` still names the
        // placeholder `r0`, which here also holds the arguments identity.
        let code = body(&[
            (Op::CollectArguments, &[R(0), R(0)]),
            (Op::LoadContextSlot, &[R(1), R(0), I(0)]),
            (Op::LoadProperty, &[R(2), R(0), K(0)]),
            (Op::Return, &[R(2)]),
        ]);
        let constants = [Constant::String {
            utf16: "length".encode_utf16().collect(),
        }];
        assert!(analyze(&code, &constants, 3, &[], &[]).is_none());
        let plan = analyze(&code, &constants, 3, &[(1, 1)], &[]).unwrap();
        assert_eq!(plan.0, [Remove, Keep, Length, Keep]);
    }

    #[test]
    fn a_use_reached_only_by_a_throw_escapes() {
        let code = body(&[
            (Op::CollectArguments, &[R(0), R(0)]),
            (
                Op::LoadPrimitive,
                &otter_bytecode::PrimitiveLiteral::Null.operands(1),
            ),
            (Op::Return, &[R(1)]),
            (Op::Return, &[R(0)]),
        ]);
        let handler = ExceptionHandler {
            start: 1,
            end: 2,
            target: 3,
            exception: 2,
        };
        assert!(analyze(&code, &[], 3, &[], &[]).is_some());
        assert!(analyze(&code, &[], 3, &[], &[handler]).is_none());
    }
}
