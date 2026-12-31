//! Published register windows across reentrant loose equality.
//!
//! # Contents
//! - Operand coercion that collects while the caller is suspended.
//! - Throw identity, normal writeback, and reuse after an abrupt completion.
//!
//! # Invariants
//! - Each comparison evaluates the hook once, with the default hint.
//! - The observed active generation is the exact compiled comparison body.
//! - The native callback retains only scalar observations across collection.
//!
//! # See also
//! - `otter_vm::RuntimeCall::loose_equal`

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#![forbid(unsafe_code)]

use otter_runtime::{
    JitDebugRequest, JitDebugTarget, JitDebugTier, JitSelection, Runtime,
    RuntimeExtensionInstaller, RuntimeNativeCall, RuntimeNativeCtx, RuntimeNativeError,
    RuntimeValue, SourceInput, ValueWindow,
};
use std::sync::{Arc, Mutex};

#[test]
fn coercion_moves_an_operand_and_resumes_the_same_comparison_once() {
    for selection in [JitSelection::InterpreterOnly, JitSelection::Template] {
        let observations = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&observations);
        let installer = RuntimeExtensionInstaller::new(move |realm| {
            let capture = Arc::clone(&capture);
            realm.install_native_global_call(
                "collectOperand",
                1,
                RuntimeNativeCall::Dynamic(Arc::new(
                    move |ctx: &mut RuntimeNativeCtx<'_>,
                          args: ValueWindow<'_>,
                          _: ValueWindow<'_>| {
                        let offset = || {
                            args.first()
                                .and_then(|v| v.as_object())
                                .map(|v| v.offset())
                                .ok_or(RuntimeNativeError::InvalidOperand)
                        };
                        let before = offset()?;
                        ctx.interp_mut()
                            .force_gc()
                            .map_err(RuntimeNativeError::from)?;
                        let after = offset()?;
                        let active: Vec<_> = ctx
                            .interp_mut()
                            .jit_code_generation_snapshot()
                            .into_iter()
                            .filter(|g| g.active_count > 0)
                            .map(|g| g.code_object_id)
                            .collect();
                        capture.lock().unwrap().push((before, after, active));
                        Ok(RuntimeValue::undefined())
                    },
                )),
            )
        });
        let mut runtime = Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(selection)
            .jit_debug(JitDebugRequest::artifacts())
            .extension_installer(installer)
            .build()
            .unwrap();
        let setup = runtime
            .run_script(
                SourceInput::from_javascript(
                    r#"
            function compareRegisters(object, key, negate) {
                return negate ? key != object : object == key;
            }
            for (let i = 0; i < 4096; i++) compareRegisters(i, i, i % 2);
        "#,
                ),
                "register-setup.js",
            )
            .unwrap();
        let entry = if matches!(selection, JitSelection::Template) {
            Some(
                setup
                    .jit_artifacts()
                    .unwrap()
                    .bundles()
                    .iter()
                    .map(|b| b.manifest())
                    .find(|m| {
                        m.function_name() == "compareRegisters"
                            && m.tier() == JitDebugTier::Template
                            && m.entry() == JitDebugTarget::Entry
                    })
                    .expect("whole-function comparison entry")
                    .code_object_id(),
            )
        } else {
            None
        };
        let result = runtime
            .run_script(
                SourceInput::from_javascript(
                    r#"
            const events = [];
            const key = ['mark', 'er'].join('');
            function operand(throws) {
                return {
                    marker: key,
                    [Symbol.toPrimitive](hint) {
                        events.push(hint);
                        collectOperand(this);
                        if (throws) throw this;
                        return this.marker;
                    }
                };
            }
            const first = compareRegisters(operand(false), key, false);
            const error = operand(true);
            let caught = false;
            try { compareRegisters(error, key, true); }
            catch (e) { caught = e === error && e.marker === 'marker'; }
            const last = compareRegisters(operand(false), key, true);
            JSON.stringify([first, caught, last, events]);
        "#,
                ),
                "register-coercion.js",
            )
            .unwrap();
        assert_eq!(
            result.completion_string(),
            r#"[true,true,false,["default","default","default"]]"#
        );
        let observations = observations.lock().unwrap();
        assert_eq!(observations.len(), 3);
        for (before, after, active) in observations.iter() {
            assert_ne!(before, after, "fresh coercion receiver must move");
            if let Some(entry) = entry {
                assert!(
                    active.contains(&entry),
                    "missing active comparison {entry} in {active:?}"
                );
            }
        }
    }
}
