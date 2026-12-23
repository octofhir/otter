//! Focused test hooks for internal VM unit tests.
//!
//! # Contents
//!
//! - Old-space object, array, WeakRef, and FinalizationRegistry constructors
//!   for raw mark/sweep regression fixtures that operate directly on a
//!   `GcHeap`.
//! - Bound-callable fixtures using the production handle-scope allocator.
//! - Read-only inspectors for invariant tests that need to assert internal
//!   rooted payloads without exposing those payloads through production APIs.
//!
//! # Invariants
//!
//! - Raw mark/sweep fixtures use old-space helpers; fixtures with an
//!   interpreter use its production rooting and allocation contracts.
//! - Production paths must use stack, runtime, or native root contracts instead
//!   of these old-space fixture helpers.
//! - This module is hidden from public API docs and is not a contributor-facing
//!   extension surface.
//!
//! # See also
//!
//! - [`crate::weak_refs`]

#[cfg(test)]
mod native_frames;
use crate::ValueWindow;
#[cfg(test)]
pub(crate) use native_frames::{
    FrameChainFixture, FrameFixture, complete_staged_call, resume_prepared_frame,
};

use crate::execution_context::ExecutionContext;
use crate::native_function::{NativeCallTarget, NativeFunction};
use crate::object::JsObject;
use crate::promise::JsPromiseHandle;
use crate::weak_refs::{self, JsFinalizationRegistry, JsWeakRef};
use crate::{JsArray, Value, VmError};

/// Minimal verifier-valid bytecode module for unit-test fixtures: one
/// `<main>` function whose body returns undefined. Fixtures that only need
/// an [`ExecutionContext`] use this instead of an empty function table,
/// which mandatory verification rejects.
pub fn minimal_bytecode_module(name: &str) -> otter_bytecode::BytecodeModule {
    let mut code = otter_bytecode::FunctionCodeBuilder::new();
    code.push(otter_bytecode::Op::ReturnUndefined, &[]);
    otter_bytecode::BytecodeModule {
        module: name.to_string(),
        template_sites: Vec::new(),
        source_kind: otter_bytecode::SourceKind::JavaScript,
        functions: vec![otter_bytecode::Function {
            id: 0,
            name: "<main>".to_string(),
            locals: 2,
            code: code.finish(),
            ..otter_bytecode::Function::default()
        }],
        constants: Vec::new(),
        module_resolutions: Vec::new(),
        module_inits: Vec::new(),
        lazy_environments: Vec::new(),
        function_source: None,
    }
}

/// Allocate an old-space object for raw mark/sweep regression fixtures.
pub fn alloc_old_object(heap: &mut otter_gc::GcHeap) -> Result<JsObject, otter_gc::OutOfMemory> {
    crate::object::alloc_object_old_for_fixture(heap)
}

/// Allocate an old-space array for raw mark/sweep regression fixtures.
pub fn alloc_old_array(heap: &mut otter_gc::GcHeap) -> Result<JsArray, otter_gc::OutOfMemory> {
    crate::array::alloc_array_old_for_fixture(heap)
}

/// Allocate an old-space array from elements for raw mark/sweep fixtures.
pub fn array_from_elements_old(
    heap: &mut otter_gc::GcHeap,
    values: impl IntoIterator<Item = Value>,
) -> Result<JsArray, otter_gc::OutOfMemory> {
    crate::array::from_elements_old_for_fixture(heap, values)
}

/// Allocate an old-space WeakRef for raw mark/sweep regression fixtures.
pub fn alloc_weak_ref(heap: &mut otter_gc::GcHeap, target: &Value) -> Result<JsWeakRef, VmError> {
    weak_refs::alloc_weak_ref_for_mark_sweep_fixture(heap, target)
}

/// Allocate an old-space FinalizationRegistry for raw mark/sweep regression
/// fixtures.
pub fn alloc_finalization_registry(
    heap: &mut otter_gc::GcHeap,
    cleanup_callback: Value,
) -> Result<JsFinalizationRegistry, VmError> {
    alloc_finalization_registry_with_context(heap, cleanup_callback, None)
}

/// Allocate an old-space FinalizationRegistry with cleanup context for raw
/// mark/sweep regression fixtures.
pub fn alloc_finalization_registry_with_context(
    heap: &mut otter_gc::GcHeap,
    cleanup_callback: Value,
    cleanup_context: Option<ExecutionContext>,
) -> Result<JsFinalizationRegistry, VmError> {
    weak_refs::alloc_finalization_registry_for_mark_sweep_fixture(
        heap,
        cleanup_callback,
        cleanup_context,
    )
}

pub fn promise_has_object_fulfill_capability(
    promise: JsPromiseHandle,
    heap: &otter_gc::GcHeap,
) -> bool {
    promise
        .debug_fulfill_reactions(heap)
        .iter()
        .any(|reaction| reaction.capability.promise.is_object())
}

pub fn promise_fulfill_reaction_count(promise: JsPromiseHandle, heap: &otter_gc::GcHeap) -> usize {
    promise.debug_fulfill_reactions(heap).len()
}

pub fn promise_fulfill_reaction_debug(
    promise: JsPromiseHandle,
    heap: &otter_gc::GcHeap,
) -> Vec<String> {
    promise
        .debug_fulfill_reactions(heap)
        .iter()
        .map(|reaction| format!("{:?}", reaction.handler))
        .collect()
}

pub fn native_function_captures(native: NativeFunction, heap: &otter_gc::GcHeap) -> Vec<Value> {
    match native.call_target(heap) {
        NativeCallTarget::StaticWithCaptures { captures, .. }
        | NativeCallTarget::Dynamic { captures, .. }
        | NativeCallTarget::LocalDynamic { captures, .. } => {
            // SAFETY: `native` is live for the duration of this call and
            // names the slab.
            unsafe {
                crate::value_slab::with_live_window(captures, |window| window.iter().collect())
            }
        }
        NativeCallTarget::Static(_) | NativeCallTarget::VmIntrinsic(_) => Vec::new(),
    }
}

/// Allocate a bound callable with neutral name/length metadata for GC fixtures.
pub fn alloc_bound_function(
    interp: &mut crate::Interpreter,
    target: Value,
    receiver: Value,
    args: ValueWindow<'_>,
) -> Result<crate::BoundFunction, VmError> {
    interp.alloc_bound_function(
        target,
        receiver,
        args,
        crate::function_metadata::BoundFunctionCreateMetadata {
            target_name: "".into(),
            length: crate::number::NumberValue::from_i32(0),
        },
        None,
    )
}

impl crate::Interpreter {
    /// Resolve the current slot, not a pre-collection offset saved by the test.
    pub(crate) fn local_is_young(&self, local: crate::Local<'_>) -> bool {
        let handle = self
            .escape_scoped(local)
            .as_raw_gc()
            .expect("heap-backed local");
        // SAFETY: the owner-checked local keeps the cell live. No allocation
        // or reentry occurs between resolving its slot and reading the header.
        unsafe { (*handle.as_header_ptr()).is_young() }
    }
}

impl crate::NativeScope<'_, '_> {
    pub(crate) fn local_is_young(&mut self, local: crate::Local<'_>) -> bool {
        self.context().interp_mut().local_is_young(local)
    }
}
