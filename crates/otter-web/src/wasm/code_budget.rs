//! Account for retained Wasmtime compilation images.
//!
//! # Contents
//! Measure the loaded image before publication and share its charge between
//! module wrappers and stores that register the module.
//!
//! # Invariants
//! The image includes executable bytes, data and metadata. Its size is known
//! after compilation. The input reservation remains live through admission.
//! Registration precedes instance allocation and start execution, so a trap
//! cannot release the charge. Link errors before registration retain nothing
//! in the store. No code bytes are copied or dereferenced.
//!
//! # See also
//! `super::compile_binary`, `super::instantiate_core` and `super::asm`.

use std::collections::HashMap;
use std::sync::Arc;

use otter_runtime::{ResourceAccount, ResourceClass, ResourceLease};

use super::{JsError, NativeError, WasmModule};

pub(super) fn admit(
    account: &ResourceAccount,
    module: &wasmtime::Module,
) -> Result<ResourceLease, JsError> {
    let range = module.image_range();
    let bytes = range.end.addr() - range.start.addr();
    account
        .reserve_exact(ResourceClass::GeneratedCodeBytes, bytes as u64)
        .map_err(|error| JsError::Native(NativeError::Resource { error }))
}

#[derive(Default)]
pub(super) struct RegisteredImages(HashMap<usize, Arc<ResourceLease>>);

impl RegisteredImages {
    pub(super) fn retain(&mut self, module: &WasmModule) -> Result<(), JsError> {
        // The map itself keeps the allocation alive, preventing key reuse.
        let key = Arc::as_ptr(&module.image).addr();
        if !self.0.contains_key(&key) {
            self.0.try_reserve(1).map_err(|error| {
                JsError::Native(NativeError::BudgetExceeded {
                    reason: error.to_string(),
                })
            })?;
            self.0.insert(key, Arc::clone(&module.image));
        }
        Ok(())
    }
}
