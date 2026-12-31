//! Start moving collection only after the target generation is installed.
//!
//! # Contents
//! - A synchronous runtime with artifact capture and a script-triggered switch.
//!
//! # Invariants
//! - Warmup uses ordinary compilation thresholds. Calling armMovingGc starts
//!   verified, full stress at the selected allocation stride.
//!
//! # See also
//! - The strict arguments and nested receiver exit fixtures.

use otter_runtime::{
    JitDebugRequest, Runtime, RuntimeExtensionInstaller, RuntimeNativeCall, RuntimeNativeCtx,
    RuntimeValue, ValueWindow,
};

pub(super) fn runtime_with_gc_switch(stride: u32) -> Runtime {
    let install = RuntimeExtensionInstaller::new(move |realm| {
        realm.install_native_global_call(
            "armMovingGc",
            0,
            RuntimeNativeCall::Dynamic(std::sync::Arc::new(
                move |ctx: &mut RuntimeNativeCtx<'_>, _: ValueWindow<'_>, _: ValueWindow<'_>| {
                    ctx.interp_mut().gc_heap_mut().set_gc_stress(stride, true);
                    Ok(RuntimeValue::undefined())
                },
            )),
        )
    });
    Runtime::builder()
        .jit_compile_threads(0)
        .jit_debug(JitDebugRequest::artifacts().with_events(true))
        .extension_installer(install)
        .build()
        .unwrap()
}
