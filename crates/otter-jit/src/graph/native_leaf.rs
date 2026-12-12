//! Admission of pure declared native calls with an evaluated explicit receiver.
//!
//! # Contents
//! - [`admit`] joins existing feedback and callable declarations to one leaf.
//! - [`entry`] resolves the VM-owned two-value entry for target encoders.
//! - [`probe_target`] selects the VM thread for indexed membership and the
//!   heap for ordinary two-value declarations.
//! - [`select_decimal_parse`] retains short radix-ten reads in generated code.
//!
//! # Invariants
//! Exact JavaScript arity, or one the row's reduction admits, and the
//! existing native identity guard precede the call. The admitted entry has no effects, allocation, collection or reentry,
//! except a row reducing to its allocating entry, which the graph calls as
//! an allocating probe at a safepoint.
//! The descriptor determines the first C argument. Both boxed operands and the
//! Probe result are shared. A miss precedes effects and resumes the source operation;
//! this module never owns a second builtin table or runtime semantic kernel.
//!
//! # See also
//! - `otter_vm::jit_static_native` owns callable identity and operand selection.
//! - `super::ir::Kind::NativeLeaf` owns canonical homes and eager recovery.

use super::ir::{BlockId, Graph, Kind};
use otter_vm::{JitCompileSnapshot, JitStaticNativeCall, native_abi as abi};

/// The full, collecting Map/Set operations admitted by the guarded method
/// lowering. Their successful mutation changes the same abstract heap read by
/// Map.get, Map.has and Set.has. A miss precedes any observable write.
pub(super) fn is_collection_mutation(id: abi::RuntimeStubId) -> bool {
    [
        abi::STUB_COLLECTION_MAP_SET_ALLOC.id,
        abi::STUB_COLLECTION_MAP_DELETE_ALLOC.id,
        abi::STUB_COLLECTION_SET_ADD_ALLOC.id,
        abi::STUB_COLLECTION_SET_DELETE_ALLOC.id,
    ]
    .contains(&id)
}

/// The existing native identity proof stays in place. Only a fixed radix of
/// ten selects the decimal classifier and bounded numeric path, which own
/// the same cold leaf.
pub(super) fn select_decimal_parse(graph: &mut Graph, layout: &[BlockId]) {
    for &block in layout {
        for index in 0..graph.block(block).body.len() {
            let node = graph.block(block).body[index];
            let call = graph.node(node);
            if call.kind != Kind::NativeLeaf(abi::STUB_PARSE_INT_LEAF.id) {
                continue;
            }
            let [_, radix] = call.inputs[..] else {
                continue;
            };
            if graph.node(radix).kind
                != Kind::ConstTagged(otter_vm::Value::number_i32(10).to_bits())
            {
                continue;
            }
            let call = graph.node_mut(node);
            call.kind = Kind::ParseDecimalInt;
            call.inputs.pop();
        }
    }
}

/// Resolve the canonical C argument and address together. Only membership
/// needs the isolate's live indexed-prototype protector. Static callable
/// admission still accepts heap leaves alone.
pub(super) fn probe_target(
    id: abi::RuntimeStubId,
) -> Result<(abi::RuntimeStubDescriptor, u64), crate::Unsupported> {
    let has = otter_vm::runtime_stubs::HAS_PROPERTY_LEAF;
    if id == has.descriptor.id && has.is_valid() {
        return Ok((has.descriptor, has.entry_addr() as u64));
    }
    let stub = entry(id)?;
    Ok((stub.descriptor, stub.entry_addr() as u64))
}

/// Exact passive entry behind an existing VM descriptor.
pub(super) fn entry(
    id: abi::RuntimeStubId,
) -> Result<otter_vm::runtime_stubs::LeafNoAllocStub2, crate::Unsupported> {
    otter_vm::runtime_stubs::leaf_no_alloc_stub2_by_id(id)
        .filter(|stub| {
            let descriptor = stub.descriptor;
            stub.is_valid()
                && descriptor.class == abi::RuntimeStubClass::LeafNoAlloc
                && descriptor.signature == abi::RuntimeStubSignature::LeafValue2
                && descriptor.safepoint == abi::RuntimeStubSafepoint::Forbidden
                && descriptor.exception == abi::RuntimeStubException::Never
                && descriptor.effects.bits() == 0
                && descriptor.result_abi == abi::RuntimeStubResultAbi::NativePair
                && descriptor.result_domain == abi::NativeResultDomain::Probe
        })
        .ok_or(crate::Unsupported::OperandShape(
            "Graph pure native leaf entry",
        ))
}

/// Admit one actual explicit-receiver call, without adapting arity or
/// effects: the leaf's exact count, or any count the row's reduction
/// admits, which the reduction (or the ordinary call it refuses to) runs.
pub(super) fn admit(
    view: &JitCompileSnapshot,
    target: JitStaticNativeCall,
    argument_count: usize,
) -> Option<&'static otter_vm::jit_static_native::JitLeafBuiltin> {
    let declaration = otter_vm::jit_static_native::jit_leaf_builtin(target.leaf_stub_id)?;
    if matches!(
        declaration.reduction,
        otter_vm::jit_static_native::JitBuiltinReduction::AllocatingEntry { .. }
    ) {
        // The graph's allocating probe owns the call: three operand words.
        let stub = otter_vm::runtime_stubs::alloc_value_stub_by_id(target.leaf_stub_id)?;
        return (view.native_call_layout.identity_byte != 0
            && stub.entry_addr().is_some()
            && stub.descriptor.signature == abi::RuntimeStubSignature::AllocValue3
            && stub.descriptor.result_domain == abi::NativeResultDomain::Probe
            && declaration
                .reduction
                .admits(declaration.argument_count, argument_count)
            && target.argument_count == declaration.argument_count
            && declaration.operand_words() <= 3)
            .then_some(declaration);
    }
    entry(target.leaf_stub_id).ok()?;
    (view.native_call_layout.identity_byte != 0
        && (argument_count == usize::from(declaration.argument_count)
            || declaration
                .reduction
                .admits(declaration.argument_count, argument_count))
        && target.argument_count == declaration.argument_count
        && declaration.operand_words() <= 2)
        .then_some(declaration)
}

#[cfg(test)]
mod tests;
