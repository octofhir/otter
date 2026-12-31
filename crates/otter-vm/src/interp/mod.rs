//! `Interpreter` inherent-method modules split out of `lib.rs`.
//!
//! Each file holds one cohesive `impl Interpreter` slice; `helpers` holds the
//! free functions that back the dispatch loop. No public-API change: `lib.rs`
//! re-exports the names that were previously defined at the crate root.
pub(crate) mod call_dispatch;
mod dispatch;
mod dispatch_ops;
pub(crate) use dispatch_ops::OpStep;
mod errors;
mod exec;
mod feedback;
mod frames;
pub(crate) use frames::NativeFrames;
pub(crate) mod helpers;
mod host;
pub(crate) mod host_call;
mod init;
pub(crate) mod jit_bake;
pub(crate) mod jit_bake_env;
mod jit_call;
mod jit_compile;
mod jit_compile_facts;
mod jit_inline_admission;
pub(crate) mod jit_intrinsic_properties;
mod jit_method_feedback;
mod jit_number_properties;
mod jit_retraining;
mod logical_frames;
mod modules;
pub(crate) mod native_entry;
mod protos;
mod prototype_shapes;
mod restore;
mod shapes;
mod stats;
#[cfg(test)]
mod tests;

pub(crate) use feedback::{MethodFeedbackDirectory, MethodFeedbackTarget};
