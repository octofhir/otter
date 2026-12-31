//! Lower scalar arguments reads against actuals and live parameter bindings.
//!
//! # Contents
//! - The physical activation owns its actual window and published object.
//! - An inline activation owns the original operands of the spliced call.
//! - A mapped read substitutes live parameter slots only for present indices.
//!
//! # Invariants
//! - A prior miss may have exposed the object and changed length or elements.
//!   Physical probes must reject such a frame before returning a scalar.
//! - Dynamic selectors have bounded size. Unproven context origins, unknown
//!   slot capacities and unsupported sites keep their bytecode operation.
//! - A missing argument is never synthesized from a formal. The source read
//!   resumes before an observable prototype lookup or key conversion.
//!
//! # See also
//! - [super::Builder::read_context_slot] owns live context facts.
//! - [super::super::arguments] handles objects surviving bytecode lowering.

#![forbid(unsafe_code)]

use super::{BranchKind, Builder, Condition, Instruction, Kind, NodeId, Op, Repr};
use otter_bytecode::ArgumentBindingStorage;
use smallvec::SmallVec;

const MAX_SELECTED_ARGUMENTS: usize = 8;

impl Builder<'_> {
    pub(super) fn visit_arguments_length(&mut self, instruction: &Instruction) {
        if self.exited_before() {
            return self.generic(instruction);
        }
        let count = if let Some(inline) = &self.inline {
            let Some(actuals) = &inline.caller.arguments else {
                return self.generic(instruction);
            };
            let Ok(count) = i32::try_from(actuals.len()) else {
                return self.generic(instruction);
            };
            self.constant_int32(count)
        } else {
            self.unpublished_argument_count()
        };
        self.write(instruction.writes[0], count);
    }

    fn unpublished_argument_count(&mut self) -> NodeId {
        self.add(Kind::CheckArgumentsElided, &[], Repr::None);
        self.add(Kind::LoadArgumentCount, &[], Repr::Int32)
    }

    pub(super) fn visit_arguments_element(&mut self, instruction: &Instruction) {
        if self.exited_before() {
            return self.generic(instruction);
        }
        let mapped = if instruction.op == Op::LoadMappedArgument {
            let context = self.read(instruction.reads[1]);
            let node = self.graph.node(context);
            let Kind::NativeNewContext(scope) = node.kind else {
                return self.generic(instruction);
            };
            if node.origin != self.graph.origin {
                return self.generic(instruction);
            }
            Some((context, scope))
        } else {
            None
        };
        let key = self.read(instruction.reads[0]);
        let index = self.int32(key);
        let value = match self.graph.node(index).kind {
            Kind::ConstInt32(i) => self.fixed_argument(index, i, mapped),
            _ => self.dynamic_argument(index, mapped),
        };
        match value {
            Some(value) => self.write(instruction.writes[0], value),
            None => self.generic(instruction),
        }
    }

    fn fixed_argument(
        &mut self,
        index: NodeId,
        i: i32,
        mapped: Option<(NodeId, u32)>,
    ) -> Option<NodeId> {
        let i = usize::try_from(i).ok()?;
        let binding = mapped.and_then(|_| self.view.code_block.scalar_argument_binding(i));
        if let Some(inline) = &self.inline {
            let &actual = inline.caller.arguments.as_ref()?.get(i)?;
            if binding.is_none() {
                return Some(self.tagged(actual));
            }
        } else if binding.is_none() {
            return Some(self.add(Kind::LoadActualArgument, &[index], Repr::Tagged));
        } else {
            let count = self.unpublished_argument_count();
            self.add(Kind::CheckBounds, &[index, count], Repr::None);
        }
        self.parameter_value(mapped?, binding?)
    }

    fn parameter_value(
        &mut self,
        (context, scope): (NodeId, u32),
        binding: ArgumentBindingStorage,
    ) -> Option<NodeId> {
        let ArgumentBindingStorage::Context { slot, .. } = binding else {
            return None;
        };
        self.view
            .code_block
            .context_contains_slot(scope, slot)
            .then(|| self.read_context_slot(context, slot))
    }

    fn dynamic_argument(&mut self, index: NodeId, mapped: Option<(NodeId, u32)>) -> Option<NodeId> {
        if let Some(inline) = &self.inline {
            let arguments = inline.caller.arguments.as_ref()?;
            if arguments.is_empty() || arguments.len() > MAX_SELECTED_ARGUMENTS {
                return None;
            }
            let actuals = arguments.clone();
            let count = actuals.len() as u8;
            let mut inputs: SmallVec<[NodeId; 4]> = smallvec::smallvec![index];
            for (i, &actual) in actuals.iter().enumerate() {
                let value = if let Some(owner) = mapped
                    && let Some(binding) = self.view.code_block.scalar_argument_binding(i)
                {
                    self.parameter_value(owner, binding)?
                } else {
                    self.tagged(actual)
                };
                inputs.push(value);
            }
            return Some(self.add(Kind::SelectArgument { count }, &inputs, Repr::Tagged));
        }
        let view = self.view;
        if mapped.is_some()
            && view
                .code_block
                .forwarded_argument_bindings()
                .nth(MAX_SELECTED_ARGUMENTS)
                .is_some()
        {
            return None;
        }
        // This node checks publication and unsigned bounds before any
        // substitution. It also supplies unmapped and extra actuals.
        let mut value = self.add(Kind::LoadActualArgument, &[index], Repr::Tagged);
        if let Some(owner) = mapped {
            for (i, binding) in view.code_block.forwarded_argument_bindings() {
                let live = self.parameter_value(owner, binding)?;
                let position = self.constant_int32(i32::from(i));
                value = self.add(
                    Kind::Select(BranchKind::Int32(Condition::Equal)),
                    &[index, position, live, value],
                    Repr::Tagged,
                );
            }
        }
        Some(value)
    }
}
