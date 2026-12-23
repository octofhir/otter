//! Shared native-compilation infrastructure for compiled tiers.
//!
//! Owns everything the machine backend consumes that is not itself a code
//! tier: offsets derived from the VM-owned entry ABI, the boxed-value encoding constants, the backend-neutral typed
//! lowering plan and the classified runtime-stub entries.
//!
//! # Contents
//! - [`abi`] — shared VM entry types and baked field offsets.
//! - [`value_abi`] — frozen JS value tag constants and pre-split immediates.
//! - [`lowering`] — [`BaselinePlan`] typed instruction stream over bytecode.
//! - [`runtime_ops`] — typed C ABI runtime transition entries.
//! - [`runtime_stub_bindings`] — the complete active JIT-owned transition
//!   inventory.
//! - [`TransitionTable`] — hook-lifetime descriptor-id-indexed resolution of
//!   that inventory for O(1) compile-time address baking.
//!
//! # Invariants
//! - Compiled functions return the VM-owned two-word `NativeResultPair`.
//!   `Success` carries a value, `SideExit` carries the exact continuation,
//!   `Throw` carries a pure exception value, and only `Fatal` consults `ctx.error`.
//! - Collecting calls preserve live tagged values in the published window,
//!   actual span or canonical tagged home region. Graph leaves unboxed homes
//!   untraced; no moving pointer survives solely in a machine register.
//! - Recovery publishes a complete initialized interpreter window from
//!   canonical homes before resuming bytecode. An adequate actual-only entry
//!   may leave that window absent while its actual span and homes remain rooted.
//! - Runtime entries install through validated descriptor bindings; every
//!   active JIT-owned slot is filled, so emitted and audited stub sets cannot
//!   drift.
//!
//! # See also
//! - [`crate::template`] — the baseline compiler consuming this module.
//! - [`crate::optimizing`] — the feedback-guided optimizing consumer.
//! - `JIT_DESIGN.md` §3.2 (backend), §3.5 (GC contract).

mod abi;
#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod actual_arguments_tests;
#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod call_trampoline_tests;
#[cfg(all(test, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod depth_tests;
mod lowering;
mod runtime_ops;
mod value_abi;
pub(crate) use abi::*;
pub(crate) use lowering::finalize_assembler;
#[cfg(target_arch = "aarch64")]
pub(crate) use lowering::reg_offset;
pub use lowering::{BackendFailure, Unsupported};
pub(crate) use lowering::{
    BaselinePlan, PACKED_REGISTER_LANES, pack_register_lanes, unpack_register_lanes,
};
pub(crate) use runtime_ops::jit_backedge_poll_stub;
use runtime_ops::*;
pub(crate) use value_abi::*;

/// GC header type tag for an ordinary `ObjectBody` (mirrors
/// `otter_vm::object::OBJECT_BODY_TYPE_TAG`). A heap cell is disambiguated by
/// this tag before an inline shape-slot read, since every cell value word is a
/// bare cage offset with no class tag of its own.
pub(crate) const OBJECT_BODY_TYPE_TAG: u32 = 0x11;

/// Hook-lifetime resolution of the JIT-owned transition inventory.
///
/// Built once when the compiler hook is constructed and reused by every
/// compilation: entries are indexed by descriptor id and validated against
/// the descriptor's signature family, so a compile bakes addresses through
/// one O(1) lookup instead of re-resolving the binding inventory.
pub struct TransitionTable {
    /// `(entry_addr, signature)` indexed by `descriptor.id - 1`; VM-owned and
    /// statically typed slots stay vacant.
    entries: Box<[(u64, Option<otter_vm::native_abi::RuntimeStubSignature>)]>,
}

impl Default for TransitionTable {
    fn default() -> Self {
        Self::resolve()
    }
}

impl TransitionTable {
    /// Resolve and validate the complete active JIT-owned binding inventory.
    #[must_use]
    pub fn resolve() -> Self {
        let descriptors = otter_vm::native_abi::RUNTIME_STUB_DESCRIPTORS;
        let mut entries = vec![(0u64, None); descriptors.len()].into_boxed_slice();
        for binding in runtime_stub_bindings() {
            let descriptor = descriptors[binding.id as usize - 1];
            assert_eq!(descriptor.id, binding.id);
            assert_eq!(descriptor.signature, binding.signature);
            assert_ne!(binding.entry_addr, 0);
            entries[binding.id as usize - 1] = (binding.entry_addr as u64, Some(binding.signature));
        }
        Self { entries }
    }

    /// Validated machine entry for `descriptor`.
    ///
    /// Panics on an unbound id or a signature-family mismatch: both are
    /// compiler-construction bugs, not runtime conditions.
    pub(crate) fn entry(&self, descriptor: otter_vm::native_abi::RuntimeStubDescriptor) -> u64 {
        let (addr, signature) = self.entries[descriptor.id as usize - 1];
        assert_eq!(
            signature,
            Some(descriptor.signature),
            "runtime stub {} has no JIT binding for its signature family",
            descriptor.id
        );
        addr
    }

    /// Validated machine entry for a status-reporting `Variadic` transition.
    pub(crate) fn variadic_entry(
        &self,
        descriptor: otter_vm::native_abi::RuntimeStubDescriptor,
    ) -> u64 {
        assert_eq!(
            descriptor.signature,
            otter_vm::native_abi::RuntimeStubSignature::Variadic
        );
        self.entry(descriptor)
    }

    /// Swap any stub entry for a test double, whatever its signature family.
    #[cfg(test)]
    pub(crate) fn replace_entry_for_test(
        &mut self,
        descriptor: otter_vm::native_abi::RuntimeStubDescriptor,
        entry_addr: usize,
    ) {
        let slot = &mut self.entries[descriptor.id as usize - 1];
        *slot = (entry_addr as u64, Some(descriptor.signature));
    }
}

/// JIT-owned runtime transitions installed into the isolate entry table at
/// compiler-hook install. Each binding names its VM descriptor id and
/// signature family; the VM validates the pairing before installation and
/// rejects an installation that leaves any active inventory slot vacant, so
/// this table is the complete machine inventory of callable transition entries.
pub(crate) fn runtime_stub_bindings() -> Vec<otter_vm::JitRuntimeStubBinding> {
    use otter_vm::native_abi as abi;
    let binding = |descriptor: abi::RuntimeStubDescriptor,
                   entry_addr: usize|
     -> otter_vm::JitRuntimeStubBinding {
        otter_vm::JitRuntimeStubBinding {
            id: descriptor.id,
            signature: descriptor.signature,
            entry_addr,
        }
    };
    macro_rules! committed_value2_binding {
        ($descriptor:expr, $entry:path, $first:ty, $second:ty) => {{
            const _: () = assert!(matches!(
                $descriptor.signature,
                abi::RuntimeStubSignature::CommittedValue2
            ));
            const _: () = assert!($descriptor.argument_count == 2);
            let typed: extern "C" fn(
                *mut JitCtx,
                $first,
                $second,
            ) -> otter_vm::native_abi::NativeResultPair = $entry;
            binding($descriptor, typed as *const () as usize)
        }};
    }
    vec![
        binding(
            abi::STUB_JIT_BACKEDGE_POLL,
            jit_backedge_poll_stub as *const () as usize,
        ),
        binding(abi::STUB_JIT_ADD, jit_add_stub as *const () as usize),
        binding(
            abi::STUB_JIT_LOAD_ELEMENT,
            jit_load_element_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_STORE_ELEMENT,
            jit_store_element_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_DEFINE_OWN_PROPERTY,
            jit_define_own_property_stub as *const () as usize,
        ),
        {
            const _: () = assert!(abi::STUB_JIT_DEOPT_CALL.argument_count == 1);
            const _: () = assert!(matches!(
                abi::STUB_JIT_DEOPT_CALL.signature,
                abi::RuntimeStubSignature::ContextWords
            ));
            let entry: unsafe extern "C" fn(*mut JitCtx, u64) -> abi::NativeResultPair =
                abi::deopt_call_entry;
            binding(abi::STUB_JIT_DEOPT_CALL, entry as *const () as usize)
        },
        binding(
            abi::STUB_JIT_LOAD_PROPERTY,
            jit_load_property_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_STORE_PROPERTY,
            jit_store_property_stub as *const () as usize,
        ),
        {
            let entry: unsafe extern "C" fn(*mut JitCtx) -> abi::NativeResultPair =
                abi::call_trampoline;
            binding(abi::STUB_JIT_CALL, entry as *const () as usize)
        },
        {
            let entry: unsafe extern "C" fn(*mut JitCtx) -> abi::NativeResultPair =
                abi::call_generic_entry;
            binding(abi::STUB_JIT_CALL_GENERIC, entry as *const () as usize)
        },
        {
            let entry: unsafe extern "C" fn(*mut JitCtx) -> abi::NativeResultPair =
                abi::call_native_entry;
            binding(abi::STUB_JIT_CALL_NATIVE, entry as *const () as usize)
        },
        {
            let entry: unsafe extern "C" fn(*mut JitCtx) -> abi::NativeResultPair =
                abi::call_stack_overflow;
            binding(abi::STUB_JIT_CALL_OVERFLOW, entry as *const () as usize)
        },
        {
            let entry: extern "C" fn(*mut JitCtx) -> abi::NativeResultPair =
                abi::prepare_activation;
            binding(
                abi::STUB_JIT_PREPARE_ACTIVATION,
                entry as *const () as usize,
            )
        },
        {
            let entry: unsafe extern "C" fn(*mut JitCtx) -> abi::NativeResultPair =
                abi::promote_entered_function;
            binding(abi::STUB_JIT_PROMOTE_ENTERED, entry as *const () as usize)
        },
        {
            let entry: extern "C" fn(*mut JitCtx, u64) -> abi::NativeResultPair =
                abi::derived_construct_result;
            binding(
                abi::STUB_JIT_DERIVED_CONSTRUCT_RESULT,
                entry as *const () as usize,
            )
        },
        {
            let entry: unsafe extern "C" fn(
                *mut JitCtx,
                *const abi::NativeResultPair,
            ) -> abi::NativeResultPair = abi::constructor_terminal;
            binding(
                abi::STUB_JIT_CONSTRUCTOR_TERMINAL,
                entry as *const () as usize,
            )
        },
        {
            const _: () = assert!(abi::STUB_CONSTRUCTOR_RECEIVER_COMMIT.argument_count == 1);
            const _: () = assert!(matches!(
                abi::STUB_CONSTRUCTOR_RECEIVER_COMMIT.signature,
                abi::RuntimeStubSignature::ContextWords
            ));
            let entry: unsafe extern "C" fn(*mut JitCtx, u64) -> abi::NativeResultPair =
                abi::constructor_receiver_commit;
            binding(
                abi::STUB_CONSTRUCTOR_RECEIVER_COMMIT,
                entry as *const () as usize,
            )
        },
        binding(
            abi::STUB_JIT_STAGE_SPREAD,
            jit_stage_spread_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_STAGE_FORWARD,
            jit_stage_forward_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_STAGE_TAIL_CALL,
            jit_stage_tail_call_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_RESOLVE_METHOD,
            jit_resolve_method_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_ROUTE_THROW,
            jit_route_throw_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_DEFINE_DATA_PROPERTY,
            jit_define_data_property_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_NEW_OBJECT,
            jit_new_object_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_NEW_NULL_PROTOTYPE_OBJECT,
            jit_new_null_prototype_object_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_COLLECT_ARGUMENTS,
            jit_collect_arguments_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_RECORD_CALL_TARGET,
            jit_record_call_target_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_NEW_ARRAY,
            jit_new_array_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_NEW_OBJECT_LITERAL,
            jit_new_object_literal_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_LOOSE_EQ,
            jit_loose_eq_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_LOAD_REGEXP,
            jit_load_regexp_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_CLASS_SUPER_CONSTRUCTOR,
            jit_class_super_constructor_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_COERCE_UNARY,
            jit_coerce_unary_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_NUMERIC_OP,
            jit_numeric_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_EXCEPTION_OP,
            jit_exception_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_ITERATOR_OP,
            jit_iterator_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_BIND_FUNCTION,
            jit_bind_function_stub as *const () as usize,
        ),
        committed_value2_binding!(
            abi::STUB_JIT_BINDING_VALUE,
            jit_binding_value_stub,
            otter_vm::Value,
            otter_vm::Value
        ),
        committed_value2_binding!(
            abi::STUB_JIT_REGEXP_EXEC,
            jit_regexp_exec_stub,
            otter_vm::Value,
            otter_vm::Value
        ),
        committed_value2_binding!(
            abi::STUB_JIT_REGEXP_TEST,
            jit_regexp_test_stub,
            otter_vm::Value,
            otter_vm::Value
        ),
        {
            const _: () = assert!(matches!(
                abi::STUB_JIT_ARRAY_SPLICE_DISCARD.signature,
                abi::RuntimeStubSignature::ReentrantValueSpan
            ));
            let entry: extern "C" fn(
                *mut JitCtx,
                *mut otter_vm::Value,
                u32,
            ) -> abi::NativeResultPair = jit_array_splice_discard_stub;
            binding(
                abi::STUB_JIT_ARRAY_SPLICE_DISCARD,
                entry as *const () as usize,
            )
        },
        {
            const _: () = assert!(matches!(
                abi::STUB_JIT_ARRAY_PUSH_MANY.signature,
                abi::RuntimeStubSignature::ReentrantValueSpan
            ));
            let entry: extern "C" fn(
                *mut JitCtx,
                *mut otter_vm::Value,
                u32,
            ) -> abi::NativeResultPair = jit_array_push_many_stub;
            binding(abi::STUB_JIT_ARRAY_PUSH_MANY, entry as *const () as usize)
        },
        committed_value2_binding!(
            abi::STUB_JIT_REGEXP_LITERAL,
            jit_regexp_literal_stub,
            u64,
            u64
        ),
        committed_value2_binding!(
            abi::STUB_JIT_GLOBAL_DECLARATION_VALUE,
            jit_global_declaration_value_stub,
            otter_vm::Value,
            u64
        ),
        {
            const _: () = assert!(abi::STUB_JIT_STRING_METHOD.argument_count == 4);
            const _: () = assert!(matches!(
                abi::STUB_JIT_STRING_METHOD.signature,
                abi::RuntimeStubSignature::ContextWords
            ));
            let entry: extern "C" fn(
                *mut JitCtx,
                otter_vm::Value,
                otter_vm::Value,
                otter_vm::Value,
                u64,
            ) -> abi::NativeResultPair = jit_string_method_stub;
            binding(abi::STUB_JIT_STRING_METHOD, entry as *const () as usize)
        },
        {
            const _: () = assert!(abi::STUB_JIT_OBJECT_PROTOCOL_VALUE.argument_count == 3);
            const _: () = assert!(matches!(
                abi::STUB_JIT_OBJECT_PROTOCOL_VALUE.signature,
                abi::RuntimeStubSignature::ContextWords
            ));
            let entry: extern "C" fn(
                *mut JitCtx,
                otter_vm::Value,
                otter_vm::Value,
                u64,
            ) -> abi::NativeResultPair = jit_object_protocol_value_stub;
            binding(
                abi::STUB_JIT_OBJECT_PROTOCOL_VALUE,
                entry as *const () as usize,
            )
        },
        binding(
            abi::STUB_JIT_DELETE_OP,
            jit_delete_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_SCALAR_VALUE,
            jit_scalar_value_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_SUPER_OP,
            jit_super_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_PRIVATE_OP,
            jit_private_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_VALUE_LOAD_OP,
            jit_value_load_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_CONSTRUCT_OP,
            jit_construct_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_STRUCTURAL_OP,
            jit_structural_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_CLASS_OP,
            jit_class_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_STATIC_CALL_OP,
            jit_static_call_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_CLASS_VALUE_OP,
            jit_class_value_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_MODULE_OP,
            jit_module_op_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_FINISH_ERROR,
            jit_finish_error_stub as *const () as usize,
        ),
        binding(
            abi::STUB_JIT_DEOPT_WRITEBACK,
            jit_deopt_writeback_entry as *const () as usize,
        ),
    ]
}

#[cfg(test)]
mod tests {
    //! Lowering-plan and stub-inventory contract tests. Machine-code execution
    //! coverage lives in [`crate::template`]'s test suite.

    use super::{BaselinePlan, Unsupported};
    use otter_bytecode::{ContextCoord, Op, Operand};
    use otter_vm::{JitCompileSnapshot, jit::JitTestInstruction};

    const STRIDE: u32 = 4;

    fn view(instrs: &[(Op, Vec<Operand>)]) -> JitCompileSnapshot {
        let instructions = instrs
            .iter()
            .enumerate()
            .map(|(idx, (op, operands))| {
                JitTestInstruction::new(*op, idx as u32, idx as u32 * STRIDE, operands.clone())
            })
            .collect();
        JitCompileSnapshot::without_feedback(0, 1, 8, instructions)
    }

    #[test]
    fn transition_bindings_cover_the_descriptor_inventory() {
        use otter_vm::native_abi::{RUNTIME_STUB_DESCRIPTORS, RuntimeStubSignature};
        let bindings = super::runtime_stub_bindings();
        let mut seen = std::collections::BTreeSet::new();
        for binding in &bindings {
            assert!(seen.insert(binding.id), "duplicate binding {}", binding.id);
            let descriptor = RUNTIME_STUB_DESCRIPTORS[binding.id as usize - 1];
            assert_eq!(descriptor.id, binding.id);
            assert_eq!(descriptor.signature, binding.signature);
            assert_ne!(binding.entry_addr, 0);
        }
        // Exactly the active JIT-owned slots.
        let jit_owned = RUNTIME_STUB_DESCRIPTORS
            .iter()
            .filter(|descriptor| {
                !matches!(
                    descriptor.signature,
                    RuntimeStubSignature::LeafValue2
                        | RuntimeStubSignature::IsolateLeafValue2
                        | RuntimeStubSignature::Float64Leaf2
                        | RuntimeStubSignature::Float64MathLeaf3
                        | RuntimeStubSignature::Float64ToWordLeaf1
                        | RuntimeStubSignature::MutatingLeafValue2
                        | RuntimeStubSignature::MutatingLeafValue3
                        | RuntimeStubSignature::AllocValue3
                )
            })
            .count();
        assert_eq!(bindings.len(), jit_owned);
    }

    #[test]
    fn lowering_plan_rejects_non_boundary_branch_target() {
        let v = view(&[
            (Op::Jump, vec![Operand::Imm32(8)]),
            (Op::ReturnUndefined, vec![]),
        ]);
        assert_eq!(
            BaselinePlan::build(&v).err(),
            Some(Unsupported::BranchTarget(9))
        );
    }

    #[test]
    fn lowering_plan_publishes_canonical_branch_target() {
        let v = view(&[
            (Op::Jump, vec![Operand::Imm32(0)]),
            (Op::ReturnUndefined, vec![]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");
        assert_eq!(
            plan.instructions[0]
                .branch_operands()
                .map(|operands| operands.target),
            Ok(1)
        );
    }

    #[test]
    fn lowering_plan_assigns_allocating_add_safepoint() {
        let v = view(&[
            (
                Op::Add,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            ),
            (Op::ReturnValue, vec![Operand::Register(2)]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");
        let id = plan
            .add_alloc_safepoints
            .get(&0)
            .copied()
            .expect("add safepoint");
        assert!(plan.safepoint_records.iter().any(|record| record.id == id));
    }

    #[test]
    fn lowering_plan_retains_one_source_record_for_ordinary_intrinsic_calls() {
        let v = view(&[
            (
                Op::Call,
                vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::ConstIndex(1),
                    Operand::Register(2),
                ],
            ),
            (
                Op::New,
                vec![
                    Operand::Register(3),
                    Operand::Register(4),
                    Operand::ConstIndex(0),
                ],
            ),
            (Op::ReturnUndefined, vec![]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");
        assert_eq!(plan.safepoint_records.len(), v.safepoints.len());
        assert!(plan.add_alloc_safepoints.is_empty());
        assert!(plan.lexical_alloc_safepoints.is_empty());
        assert_eq!(plan.instructions[0].call_operands().unwrap().callee, 1);
        assert_eq!(plan.instructions[1].call_operands().unwrap().callee, 4);
    }

    #[test]
    fn lowering_plan_publishes_typed_fixed_operands() {
        let v = view(&[
            (
                Op::LoadInt32,
                vec![Operand::Register(0), Operand::Imm32(42)],
            ),
            (
                Op::LoadString,
                vec![Operand::Register(1), Operand::ConstIndex(0)],
            ),
            (
                Op::Add,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            ),
            (Op::Neg, vec![Operand::Register(3), Operand::Register(2)]),
            (
                Op::StoreLocal,
                vec![Operand::Register(3), Operand::Imm32(7)],
            ),
            (
                Op::LoadElement,
                vec![
                    Operand::Register(4),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            ),
            (
                Op::StoreElement,
                vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::Register(3),
                ],
            ),
            (Op::ReturnValue, vec![Operand::Register(3)]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");

        assert_eq!(plan.instructions.len(), v.instructions.len());
        assert_eq!(plan.instructions[0].op, Op::LoadInt32);
        assert_eq!(plan.instructions[0].byte_pc, v.instructions[0].byte_pc);
        let load = plan.instructions[0]
            .load_int32_operands()
            .expect("LoadInt32 operands");
        assert_eq!((load.dst, load.value), (0, 42));
        let string = plan.instructions[1]
            .constant_operands()
            .expect("LoadString operands");
        assert_eq!((string.dst, string.constant), (1, 0));
        let add = plan.instructions[2]
            .binary_operands()
            .expect("Add operands");
        assert_eq!((add.dst, add.lhs, add.rhs), (2, 0, 1));
        let neg = plan.instructions[3].unary_operands().expect("Neg operands");
        assert_eq!((neg.dst, neg.src), (3, 2));
        let store = plan.instructions[4]
            .local_operands()
            .expect("StoreLocal operands");
        assert_eq!((store.value, store.local), (3, 7));
        let load_element = plan.instructions[5]
            .element_load_operands()
            .expect("LoadElement operands");
        assert_eq!(
            (load_element.dst, load_element.receiver, load_element.index),
            (4, 0, 1)
        );
        let store_element = plan.instructions[6]
            .element_store_operands()
            .expect("StoreElement operands");
        assert_eq!(
            (
                store_element.receiver,
                store_element.index,
                store_element.value
            ),
            (0, 1, 3)
        );
        assert_eq!(
            plan.instructions[7]
                .source_operands()
                .map(|operands| operands.src),
            Ok(3)
        );
    }

    #[test]
    fn template_admits_object_spread_with_its_three_registers() {
        use crate::template::plan::{TemplateOp, TemplatePlan};

        let view = view(&[
            (
                Op::CopyDataProperties,
                vec![
                    Operand::Register(0),
                    Operand::Register(2),
                    Operand::Register(1),
                ],
            ),
            (Op::ReturnValue, vec![Operand::Register(0)]),
        ]);
        let plan = TemplatePlan::build(&view).expect("object-spread template");
        assert!(matches!(
            plan.instructions[0].op,
            TemplateOp::StructuralOp {
                opcode,
                arg0: 0,
                arg1: 2,
                arg2: 1,
            } if opcode == Op::CopyDataProperties as u8
        ));
    }

    #[test]
    fn lowering_plan_preserves_to_primitive_hint() {
        let v = view(&[
            (
                Op::ToPrimitive,
                vec![
                    Operand::Register(1),
                    Operand::Register(0),
                    Operand::ConstIndex(7),
                ],
            ),
            (Op::ReturnValue, vec![Operand::Register(1)]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");
        let operands = plan.instructions[0]
            .to_primitive_operands()
            .expect("ToPrimitive operands");
        assert_eq!((operands.dst, operands.src, operands.hint), (1, 0, 7));
    }

    #[test]
    fn lowering_plan_publishes_property_and_schema_binding_operands() {
        let v = view(&[
            (
                Op::LoadProperty,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::ConstIndex(7),
                ],
            ),
            (
                Op::StoreProperty,
                vec![
                    Operand::Register(0),
                    Operand::ConstIndex(7),
                    Operand::Register(2),
                    Operand::Register(3),
                ],
            ),
            (
                Op::LoadContextSlotChecked,
                vec![
                    Operand::Register(4),
                    Operand::Register(6),
                    Operand::Imm32(ContextCoord::new(1, 5).unwrap().to_imm32()),
                ],
            ),
            (
                Op::StoreContextSlotChecked,
                vec![
                    Operand::Register(4),
                    Operand::Register(6),
                    Operand::Imm32(ContextCoord::new(1, 5).unwrap().to_imm32()),
                ],
            ),
            (
                Op::StoreGlobalChecked,
                vec![
                    Operand::Register(4),
                    Operand::ConstIndex(7),
                    Operand::Register(5),
                ],
            ),
            (
                Op::DefineGlobalVar,
                vec![Operand::ConstIndex(7), Operand::Register(4)],
            ),
            (Op::ReturnValue, vec![Operand::Register(4)]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");

        let load = plan.instructions[0]
            .property_load_operands()
            .expect("LoadProperty operands");
        assert_eq!((load.dst, load.object, load.name), (2, 0, 7));
        let store = plan.instructions[1]
            .property_store_operands()
            .expect("StoreProperty operands");
        assert_eq!(
            (store.object, store.name, store.value, store.scratch),
            (0, 7, 2, 3)
        );
        // The context register is a boxed input like any other value: the
        // checked load passes it alone, the checked store after the value.
        let load_slot = plan.instructions[2]
            .binding_value_operands()
            .expect("LoadContextSlotChecked binding operands");
        assert_eq!(load_slot.result, Some(4));
        assert_eq!(load_slot.values, [Some(6), None]);
        let store_slot = plan.instructions[3]
            .binding_value_operands()
            .expect("StoreContextSlotChecked binding operands");
        assert_eq!(store_slot.result, None);
        assert_eq!(store_slot.values, [Some(4), Some(6)]);
        let store_global = plan.instructions[4]
            .binding_value_operands()
            .expect("StoreGlobalChecked binding operands");
        assert_eq!(store_global.result, None);
        assert_eq!(store_global.values, [Some(4), Some(5)]);
        let declaration = plan.instructions[5]
            .global_declaration_operands()
            .expect("DefineGlobalVar declaration operands");
        assert_eq!(declaration.values, [Some(4), None]);
    }

    #[test]
    fn lowering_plan_owns_variadic_operand_tails() {
        let v = view(&[
            (
                Op::NewArray,
                vec![
                    Operand::Register(0),
                    Operand::ConstIndex(2),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            ),
            (
                Op::MakeClosure,
                vec![
                    Operand::Register(4),
                    Operand::ConstIndex(9),
                    Operand::Register(6),
                ],
            ),
            (
                Op::CopyContext,
                vec![Operand::Register(5), Operand::Register(6)],
            ),
            (
                Op::DefineDataProperty,
                vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            ),
            (Op::ReturnValue, vec![Operand::Register(0)]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");

        let array = plan.instructions[0]
            .new_array_operands()
            .expect("NewArray operands");
        assert_eq!(array.dst, 0);
        assert_eq!(plan.register_tail(array.elements), Ok(&[1, 2][..]));
        let closure = plan.instructions[1]
            .make_closure_operands()
            .expect("MakeClosure operands");
        assert_eq!((closure.dst, closure.function, closure.context), (4, 9, 6));
        let copy = plan.instructions[2]
            .unary_operands()
            .expect("CopyContext operands");
        assert_eq!((copy.dst, copy.src), (5, 6));
        let triple = plan.instructions[3]
            .triple_operands()
            .expect("DefineDataProperty operands");
        assert_eq!((triple.first, triple.second, triple.third), (0, 1, 2));
    }

    #[test]
    fn lowering_plan_decodes_context_operations() {
        let coord = ContextCoord::new(2, 7).unwrap();
        let v = view(&[
            (Op::LoadClosureContext, vec![Operand::Register(0)]),
            (
                Op::CreateContext,
                vec![
                    Operand::Register(1),
                    Operand::Register(0),
                    Operand::Imm32(3),
                ],
            ),
            (
                Op::LoadContextSlot,
                vec![
                    Operand::Register(2),
                    Operand::Register(1),
                    Operand::Imm32(coord.to_imm32()),
                ],
            ),
            (
                Op::StoreContextSlot,
                vec![
                    Operand::Register(2),
                    Operand::Register(1),
                    Operand::Imm32(coord.to_imm32()),
                ],
            ),
            (
                Op::CopyContext,
                vec![Operand::Register(3), Operand::Register(1)],
            ),
            (
                Op::Eval,
                vec![
                    Operand::Register(4),
                    Operand::Register(2),
                    Operand::Register(1),
                    Operand::Imm32(5),
                ],
            ),
            (
                Op::ReturnDerived,
                vec![
                    Operand::Register(4),
                    Operand::Register(2),
                    Operand::Imm32(otter_bytecode::ContextCoord { depth: 0, slot: 1 }.to_imm32()),
                ],
            ),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");
        assert_eq!(plan.instructions[0].destination_operands().unwrap().dst, 0);
        let create = plan.instructions[1].create_context_operands().unwrap();
        assert_eq!((create.dst, create.parent, create.scope), (1, 0, 3));
        for index in [2, 3] {
            let slot = plan.instructions[index].context_slot_operands().unwrap();
            assert_eq!((slot.value, slot.context, slot.coord), (2, 1, coord));
        }
        let eval = plan.instructions[5].eval_operands().unwrap();
        assert_eq!((eval.dst, eval.src, eval.context, eval.flags), (4, 2, 1, 5));
        let ret = plan.instructions[6].return_derived_operands().unwrap();
        assert_eq!((ret.value, ret.context, ret.depth, ret.slot), (4, 2, 0, 1));
        // Both context allocations own a full-window allocating safepoint.
        assert_eq!(plan.lexical_alloc_safepoints.len(), 2);
        for index in [1, 4] {
            let id = plan.lexical_alloc_safepoints[&plan.instructions[index].byte_pc];
            assert!(plan.safepoint_records.iter().any(|record| record.id == id));
        }
    }

    #[test]
    fn lowering_plan_owns_call_operand_tails() {
        let v = view(&[
            (
                Op::Call,
                vec![
                    Operand::Register(0),
                    Operand::Register(1),
                    Operand::ConstIndex(2),
                    Operand::Register(2),
                    Operand::Register(3),
                ],
            ),
            (
                Op::CallMethodValue,
                vec![
                    Operand::Register(4),
                    Operand::Register(1),
                    Operand::ConstIndex(7),
                    Operand::ConstIndex(1),
                    Operand::Register(2),
                ],
            ),
            (Op::ReturnValue, vec![Operand::Register(0)]),
        ]);
        let plan = BaselinePlan::build(&v).expect("plan");

        let call = plan.instructions[0].call_operands().expect("Call operands");
        assert_eq!((call.dst, call.callee), (0, 1));
        assert_eq!(plan.register_tail(call.arguments), Ok(&[2, 3][..]));

        let method = plan.instructions[1]
            .method_call_operands()
            .expect("CallMethodValue operands");
        assert_eq!((method.dst, method.receiver, method.name), (4, 1, 7));
        assert_eq!(plan.register_tail(method.arguments), Ok(&[2][..]));
    }
}

#[cfg(test)]
#[path = "entry/native_kind_tests.rs"]
mod native_kind_tests;
