//! Exact observed-family selection for generated receiver plans.
//!
//! # Contents
//! - Read-only finalized-head selection on actual closure/class GC owners.
//! - Borrowed caller ownership and lazy scalar observation at the exact source.
//! - The already published child supplies the suspended caller's native return.
//!
//! # Invariants
//! No function-id alias or process-address key selects a family. The weak
//! identity index resolves it without a heap walk and cannot collect; only an
//! attached closure/class family with a finalized, bakeable root is returned. Scalar feedback is not a root or code-ID
//! census entry. Exact caller/inline attribution precedes the sole feedback
//! owner's terminal guard; only then may its noalloc observation read a layout.
//! Bound/proxy/native new.targets keep semantic family sampling
//! but use canonical receiver preparation with the current generated encoders.
//!
//! # See also
//! - `owner` publishes the exact actual-constructor head before allocation.
//! - `crate::interp::jit_compile` bakes immutable shapes from this selection.

use super::ConstructorLayout;
use crate::heap_read::CurrentPayload as _;
use crate::{ExecutionContext, Interpreter, VmError};

/// The finalized, attached family `family_id` of base constructor `base`,
/// with its new.target owner function and whether that owner is a class.
pub(crate) fn finalized_layout(
    heap: &impl crate::heap_read::HeapRead,
    shared: &crate::compile_shared::CompileShared,
    family_id: u64,
    base: u32,
) -> Option<(ConstructorLayout, u32, bool)> {
    if family_id == 0 {
        return None;
    }
    let layout = shared.constructor_families.try_get(family_id)?;
    let (finalized, detached, layout_base, (owner, owner_fid)) =
        heap.read_payload(layout, |body| {
            (
                body.finalized(),
                body.detached(),
                body.base_function_id(),
                body.owner(),
            )
        });
    if !finalized || detached || layout_base != base {
        return None;
    }
    match owner {
        super::ConstructorFamilyOwner::Class => Some((layout, owner_fid, true)),
        super::ConstructorFamilyOwner::Closure => Some((layout, owner_fid, false)),
        super::ConstructorFamilyOwner::Other => None,
    }
}

impl Interpreter {
    /// Called after rooted receiver preparation selected/finalized its exact
    /// family; `caller` is the suspended source frame of the published `child`.
    /// The caller's safepoint recipe resolves inline and root source alike.
    pub(crate) fn record_prepared_construct_family(
        &self,
        context: Option<&ExecutionContext>,
        caller: &crate::native_abi::Frame,
        child: &crate::native_abi::Frame,
    ) -> Result<(), VmError> {
        if caller.header.kind == crate::native_abi::NativeFrameKind::Host {
            return Ok(());
        }
        // The actual activation may have no source or an unrelated admitted
        // chunk. Borrow its context only inside this isolate's current space;
        // otherwise resolve the real caller owner through the canonical lookup.
        // No callee context or synthetic source participates in attribution.
        let owned;
        let context = match context {
            Some(context) if std::sync::Arc::ptr_eq(context.space(), self.code_space()) => context,
            _ => {
                owned = self.function_context(None, caller.header.function_id)?;
                &owned
            }
        };
        let anchor = self.jit_child_return_pc(caller, child);
        let (fid, pc) = crate::runtime_activation::semantic_source::frame_semantic_source_at(
            self, context, caller, anchor,
        )?;
        let entry = self.entry_function(Some(context), fid)?;
        let function = entry.body().ok().flatten().ok_or(VmError::InvalidOperand)?;
        let instruction = function
            .instr_at_index(pc as usize)
            .ok_or(VmError::InvalidOperand)?;
        if !matches!(
            function.op(instruction),
            otter_bytecode::Op::New
                | otter_bytecode::Op::NewSpread
                | otter_bytecode::Op::SuperConstruct
                | otter_bytecode::Op::SuperConstructSpread
        ) {
            // A host/Reflect.construct body has no source allocation-plan slot.
            // Its actual GC-owned new.target still owns the family normally.
            return Ok(());
        }
        let layout = child.construct_layout.get();
        let Some(slot) = instruction.call_slot() else {
            return Ok(());
        };
        slot.record_construct_family(|| {
            if layout.is_null() {
                0
            } else {
                self.gc_heap.read_payload(
                    layout,
                    |body| if body.finalized() { body.family_id } else { 0 },
                )
            }
        });
        Ok(())
    }
}
