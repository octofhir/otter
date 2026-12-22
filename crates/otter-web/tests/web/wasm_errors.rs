//! Actual Wasmtime host traps, intrinsic errors and moving exception identity.
//!
//! # Contents
//! - Export and start-function structural/control/OOM propagation.
//! - Catchable class projection and original user-value JSTag round trips.
//! - Collecting externref imports using the existing borrowed Caller.
//!
//! # Invariants
//! - Every transport proof executes a compiled Wasmtime function or start body.
//! - Fatal causes cannot reach either Wasm catch_all or JavaScript catch/reject.
//! - GC callbacks retain scoped values and record scalar results; assertions run
//!   outside the native ABI. Strong-root cleanup precedes consuming the scope.
//! - OOM transport uses a real completed Error-allocation refusal at the cap;
//!   explicitly authored native OOM retains its ordinary catchable domain.
//! - Mutable JS constructor bindings never select engine-produced errors.
//!
//! # See also
//! - `otter_web::wasm` owns the existing Wasmtime Store and typed boundary.

use super::*;
use otter_runtime::marshal::JsError;
use otter_runtime::{
    DiagnosticCode, OtterError, RuntimeExtensionInstaller, RuntimeNativeCall, RuntimeNativeCtx,
    RuntimeNativeError, RuntimeValue,
};
use otter_vm::ValueWindow;
use std::sync::{Arc, Mutex};

fn bytes(wat: &str) -> String {
    wat::parse_str(wat)
        .expect("verified Wasm fixture")
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[derive(Debug, Clone)]
struct Motion {
    before: u32,
    after: u32,
    marker: f64,
    minor_before: u64,
    minor_after: u64,
}
#[derive(Default)]
struct Records {
    motions: Vec<Result<Motion, String>>,
    oom: Option<(u64, u64)>,
}

fn fail(code: f64) -> RuntimeNativeError {
    match code as u32 {
        0 => RuntimeNativeError::InvalidOperand,
        1 => RuntimeNativeError::MissingReturn,
        2 => RuntimeNativeError::Interrupted,
        3 => RuntimeNativeError::BudgetExceeded {
            reason: "original wasm callback budget".into(),
        },
        4 => RuntimeNativeError::Exit { code: 27 },
        _ => RuntimeNativeError::SyntaxError {
            name: "wasm failure",
            reason: "original syntax payload".into(),
        },
    }
}

fn runtime(records: Arc<Mutex<Records>>) -> Runtime {
    Runtime::builder()
        .with_web_apis()
        .max_heap_bytes(8 * 1024 * 1024)
        .extension_installer(RuntimeExtensionInstaller::new(move |realm| {
            realm.install_native_global_call(
                "wasmFailure",
                1,
                RuntimeNativeCall::Dynamic(Arc::new(
                    |_ctx: &mut RuntimeNativeCtx<'_>,
                     args: ValueWindow<'_>,
                     _state: ValueWindow<'_>| {
                        Err(fail(args.first().and_then(|v| v.as_f64()).unwrap_or(0.0)))
                    },
                )),
            )?;
            realm.install_native_global_call(
                "wasmReset",
                0,
                RuntimeNativeCall::Dynamic(Arc::new(
                    |ctx: &mut RuntimeNativeCtx<'_>,
                     _args: ValueWindow<'_>,
                     _state: ValueWindow<'_>| {
                        ctx.interp_mut().gc_heap_mut().set_gc_stress(0, false);
                        Ok(RuntimeValue::undefined())
                    },
                )),
            )?;
            let motion_records = records.clone();
            realm.install_native_global_call(
                "wasmMove",
                1,
                RuntimeNativeCall::Dynamic(Arc::new(
                    move |ctx: &mut RuntimeNativeCtx<'_>,
                          args: ValueWindow<'_>,
                          _state: ValueWindow<'_>| {
                        ctx.scope(|mut scope| {
                            let value = scope.argument(args, 0);
                            let root = scope.persistent_root_insert(value);
                            let ambient = scope.async_context();
                            let moved = scope.with_async_context(ambient, |ctx| {
                                let before = ctx
                                    .persistent_root_get(root)
                                    .and_then(|value| value.as_object())
                                    .ok_or(RuntimeNativeError::InvalidOperand)?
                                    .offset();
                                let stats = ctx.interp_mut().gc_stats_snapshot();
                                ctx.interp_mut().force_gc().map_err(|error| {
                                    JsError::from_vm(ctx.interp_mut(), error.into())
                                        .into_native("wasmMove")
                                })?;
                                let after = ctx
                                    .persistent_root_get(root)
                                    .and_then(|value| value.as_object())
                                    .ok_or(RuntimeNativeError::InvalidOperand)?
                                    .offset();
                                let after_stats = ctx.interp_mut().gc_stats_snapshot();
                                Ok::<_, RuntimeNativeError>((
                                    before,
                                    after,
                                    stats.minor_gc_cycles,
                                    after_stats.minor_gc_cycles,
                                ))
                            });
                            // Remove the existing strong root on both collector
                            // success and failure. Both Local aliases are still
                            // traced by this live, unfinished outer scope.
                            let retained = scope
                                .take_persistent_root(root)
                                .ok_or(RuntimeNativeError::InvalidOperand)?;
                            if !scope.strict_equals(retained, value) {
                                return Err(RuntimeNativeError::InvalidOperand);
                            }
                            let (before, after, minor_before, minor_after) = moved?;
                            let marker = scope.get(value, "marker")?;
                            let marker = scope.number_value(marker)?;
                            motion_records
                                .lock()
                                .map_err(|_| RuntimeNativeError::InvalidOperand)?
                                .motions
                                .push(Ok(Motion {
                                    before,
                                    after,
                                    marker,
                                    minor_before,
                                    minor_after,
                                }));
                            Ok(scope.finish(value))
                        })
                    },
                )),
            )?;
            let oom_records = records.clone();
            realm.install_native_global_call(
                "wasmAllocate",
                0,
                RuntimeNativeCall::Dynamic(Arc::new(
                    move |ctx: &mut RuntimeNativeCtx<'_>,
                          _args: ValueWindow<'_>,
                          _state: ValueWindow<'_>| {
                        // Enter a real completed native call. Building its
                        // oversized SyntaxError fails the actual VM cap; the
                        // existing Host completion imports that exact failure.
                        // A direct scope.string refusal would instead author
                        // a catchable NativeError::OutOfMemory.
                        let result = ctx.scope(|mut scope| {
                            let callback = scope
                                .global("wasmHugeError")
                                .ok_or(RuntimeNativeError::InvalidOperand)?;
                            let receiver = scope.undefined();
                            let value = scope.call(callback, receiver, &[])?;
                            Ok(scope.finish(value))
                        });
                        if let Err(RuntimeNativeError::ExecutionFailure(failure)) = &result
                            && let otter_vm::VmError::OutOfMemory {
                                requested_bytes,
                                heap_limit_bytes,
                            } = failure.error
                        {
                            oom_records
                                .lock()
                                .map_err(|_| RuntimeNativeError::InvalidOperand)?
                                .oom = Some((requested_bytes, heap_limit_bytes));
                        }
                        result
                    },
                )),
            )?;
            realm.install_native_global_call(
                "wasmHugeError",
                0,
                RuntimeNativeCall::Dynamic(Arc::new(
                    |_ctx: &mut RuntimeNativeCtx<'_>,
                     _args: ValueWindow<'_>,
                     _state: ValueWindow<'_>| {
                        Err(RuntimeNativeError::SyntaxError {
                            name: "wasmHugeError",
                            reason: "s".repeat(16 * 1024 * 1024),
                        })
                    },
                )),
            )?;
            Ok(())
        }))
        .build()
        .expect("Wasm runtime")
}

const CALL: &str = r#"(module
    (import "env" "callback" (func $callback))
    (func (export "call") (result i32)
      (block $caught (try_table (catch_all $caught) call $callback)
        i32.const 1 return)
      i32.const 2))"#;
const START: &str = r#"(module
    (import "env" "callback" (func $callback))
    (func $start call $callback) (start $start))"#;

#[test]
fn wasm_export_and_start_keep_typed_fatal_control_and_actual_oom() {
    for start in [false, true] {
        for code in 0..=5 {
            let records = Arc::new(Mutex::new(Records::default()));
            let mut runtime = runtime(records.clone());
            let binary = bytes(if start { START } else { CALL });
            let callback = if code == 5 {
                "wasmAllocate()".to_owned()
            } else {
                format!("wasmFailure({code})")
            };
            let invoke = if start {
                "new WebAssembly.Instance(module, imports)"
            } else {
                "new WebAssembly.Instance(module, imports).exports.call()"
            };
            let result = runtime.run_script(
                SourceInput::from_javascript(format!(
                    r#"
                wasmReset(); globalThis.wasmCaught=0; globalThis.wasmReturned=0;
                const module=new WebAssembly.Module(new Uint8Array([{binary}]));
                const imports={{env:{{callback:()=>{callback}}}}};
                try {{ {invoke}; wasmReturned++; }} catch(error) {{ wasmCaught++; }}
                91;
            "#
                )),
                "wasm-fatal.js",
            );
            if code == 4 {
                assert_eq!(result.expect("typed exit completion").exit_code(), 27);
            } else {
                let error = result.expect_err("fatal host cause must leave actual Wasmtime call");
                match code {
                    0 | 1 => assert!(
                        matches!(error,OtterError::Internal{ref code,..} if code==DiagnosticCode::VmBytecodeInvariant.as_str()),
                        "{error:?}"
                    ),
                    2 => assert!(matches!(error, OtterError::Interrupted), "{error:?}"),
                    3 => assert!(
                        matches!(error,OtterError::Runtime{ref diagnostic} if diagnostic.code==DiagnosticCode::BudgetExceeded.as_str() && diagnostic.message=="original wasm callback budget"),
                        "{error:?}"
                    ),
                    _ => {
                        let OtterError::OutOfMemory {
                            requested_bytes,
                            heap_limit_bytes,
                        } = error
                        else {
                            panic!("{error:?}")
                        };
                        assert!(requested_bytes > heap_limit_bytes);
                        assert_eq!(heap_limit_bytes, 8 * 1024 * 1024);
                        assert_eq!(
                            records.lock().unwrap().oom,
                            Some((requested_bytes, heap_limit_bytes)),
                            "exact real allocator cause crosses typed trap"
                        );
                    }
                }
            }
            assert_eq!(
                eval_string(&mut runtime, "wasmCaught+'|'+wasmReturned"),
                "0|0"
            );
        }
    }
}

#[test]
fn wasm_intrinsic_classes_ignore_changed_namespace_constructors() {
    let mut runtime = runtime(Arc::new(Mutex::new(Records::default())));
    let trap = bytes("(module (func (export \"trap\") unreachable))");
    let imports = bytes(START);
    eval_string(
        &mut runtime,
        &format!(
            r#"
      const compileProto=WebAssembly.CompileError.prototype;
      const linkProto=WebAssembly.LinkError.prototype;
      const runtimeProto=WebAssembly.RuntimeError.prototype;
      const typeProto=TypeError.prototype;
      const trapModule=new WebAssembly.Module(new Uint8Array([{trap}]));
      const importModule=new WebAssembly.Module(new Uint8Array([{imports}]));
      const instance=new WebAssembly.Instance(trapModule);
      globalThis.errorCalls=0; globalThis.wasmClasses=[];
      WebAssembly.CompileError=WebAssembly.LinkError=WebAssembly.RuntimeError=TypeError=function changed(){{errorCalls++;throw 99;}};
      for(const [f,proto] of [
        [()=>new WebAssembly.Module(new Uint8Array([0,1,2])),compileProto],
        [()=>new WebAssembly.Instance(importModule),linkProto],
        [()=>instance.exports.trap(),runtimeProto],
        [()=>new WebAssembly.Module(null),typeProto]]){{
          try{{f();wasmClasses.push(false);}}catch(error){{wasmClasses.push(Object.getPrototypeOf(error)===proto && error instanceof Error);}}
      }}
      WebAssembly.compile(new Uint8Array([0,1,2])).catch(error=>wasmClasses.push(Object.getPrototypeOf(error)===compileProto));
      WebAssembly.instantiate(importModule).catch(error=>wasmClasses.push(Object.getPrototypeOf(error)===linkProto));
    "#
        ),
    );
    assert_eq!(
        eval_string(&mut runtime, "wasmClasses.join('|')+'|'+errorCalls"),
        "true|true|true|true|true|true|0"
    );
}

#[test]
fn wasm_catchable_host_class_and_getter_throw_keep_their_original_causes() {
    let mut runtime = runtime(Arc::new(Mutex::new(Records::default())));
    let binary = bytes(START);
    eval_string(
        &mut runtime,
        &format!(
            r#"
        const module=new WebAssembly.Module(new Uint8Array([{binary}]));
        const syntaxProto=SyntaxError.prototype; globalThis.wasmOut=[];
        SyntaxError=function changed(){{throw 94;}};
        try{{new WebAssembly.Instance(module,{{env:{{callback:()=>wasmFailure(99)}}}});}}
        catch(error){{wasmOut.push(Object.getPrototypeOf(error)===syntaxProto && error.message==='wasm failure: original syntax payload');}}
        wasmReset(); const original={{marker:731}}; original.self=original;
        const imports={{get env(){{wasmMove(original);throw original;}}}};
        try{{new WebAssembly.Instance(module,imports);}}catch(error){{wasmOut.push(error===original && error.self===original && error.marker===731);}}
        WebAssembly.instantiate(module,imports).catch(error=>wasmOut.push(error===original && error.self===original));
        wasmReset(); const prototypeCause={{marker:731}}; prototypeCause.self=prototypeCause;
        globalThis.wasmPrototypeStarts=0;
        Object.defineProperty(WebAssembly,'__instanceProto',{{configurable:true,get(){{wasmMove(prototypeCause);throw prototypeCause;}}}});
        try{{new WebAssembly.Instance(module,{{env:{{callback:()=>{{wasmPrototypeStarts++;}}}}}});}}
        catch(error){{wasmOut.push(error===prototypeCause && error.self===prototypeCause && error.marker===731);}}
    "#
        ),
    );
    assert_eq!(
        eval_string(&mut runtime, "wasmOut.join('|')+'|'+wasmPrototypeStarts"),
        "true|true|true|true|1"
    );
}

#[test]
fn wasm_externref_imports_and_jstag_roundtrip_moving_identity() {
    let binary = bytes(
        r#"(module
        (import "env" "callback" (func $callback (param externref) (result externref)))
        (import "env" "jsTag" (tag $jsTag (param externref)))
        (func (export "call") (param externref) (result externref)
          (block $caught (result externref)
            (try_table (result externref) (catch $jsTag $caught)
              local.get 0 call $callback)))
        (func (export "uncaught") (param externref) (result externref)
          local.get 0 call $callback))"#,
    );
    for (thrown, caught_in_wasm) in [(false, true), (true, true), (true, false)] {
        let records = Arc::new(Mutex::new(Records::default()));
        let mut runtime = runtime(records.clone());
        let callback = if thrown {
            "value=>{const moved=wasmMove(value);throw moved;}"
        } else {
            "value=>wasmMove(value)"
        };
        let invoke = if caught_in_wasm {
            "instance.exports.call(fresh)"
        } else {
            "(()=>{try{instance.exports.uncaught(fresh);return null;}catch(error){return error;}})()"
        };
        assert_eq!(
            eval_string(
                &mut runtime,
                &format!(
                    r#"
            const module=new WebAssembly.Module(new Uint8Array([{binary}]));
            const instance=new WebAssembly.Instance(module,{{env:{{callback:{callback},jsTag:WebAssembly.JSTag}}}});
            wasmReset(); const fresh={{marker:731}}; fresh.self=fresh; const alias=fresh;
            const result={invoke};
            [result===fresh,result===alias,result.self===fresh,result.marker].join('|');
        "#
                )
            ),
            "true|true|true|731"
        );
        let records = records.lock().unwrap();
        assert_eq!(records.motions.len(), 1);
        let motion = records.motions[0].as_ref().expect("actual scoped motion");
        assert_ne!(
            motion.before, motion.after,
            "young payload actually evacuated during import"
        );
        assert_eq!(motion.marker, 731.0);
        assert!(motion.minor_after > motion.minor_before);
    }
}

#[test]
fn wasm_error_materialization_failure_cannot_be_rejected_or_caught_as_undefined() {
    for asynchronous in [false, true] {
        let mut runtime = runtime(Arc::new(Mutex::new(Records::default())));
        let binary = bytes(START);
        let invoke = if asynchronous {
            "WebAssembly.instantiate(module,imports).then(()=>wasmHandled++,()=>wasmHandled++);"
        } else {
            "try{new WebAssembly.Instance(module,imports);wasmHandled++;}catch(error){wasmHandled++;}"
        };
        let error = runtime
            .run_script(
                SourceInput::from_javascript(format!(
                    r#"
            wasmReset();globalThis.wasmHandled=0;
            const module=new WebAssembly.Module(new Uint8Array([{binary}]));
            const imports={{env:{{callback:()=>wasmHugeError()}}}};
            {invoke}
        "#
                )),
                "wasm-materialize-oom.js",
            )
            .expect_err("actual oversized Error string fails materialization");
        assert!(
            matches!(error,OtterError::OutOfMemory{requested_bytes,heap_limit_bytes}
            if requested_bytes>heap_limit_bytes && heap_limit_bytes==8*1024*1024),
            "{error:?}"
        );
        assert_eq!(eval_string(&mut runtime, "wasmHandled"), "0");
    }
}

#[test]
fn wasm_pinned_intrinsics_keep_descriptors_and_realm_identity_after_full_gc() {
    let mut runtime = runtime(Arc::new(Mutex::new(Records::default())));
    let realm = runtime.create_realm().expect("additional Web realm");
    let trap = bytes("(module (func (export \"trap\") unreachable))");
    let source = format!(
        r#"
        globalThis.wasmOriginals=['CompileError','LinkError','RuntimeError'].map(name=>WebAssembly[name]);
        globalThis.wasmDescriptorProof=wasmOriginals.map(ctor=>{{
            const prototype=ctor.prototype;
            const c=Object.getOwnPropertyDescriptor(ctor,'prototype');
            const n=Object.getOwnPropertyDescriptor(prototype,'name');
            const e=new ctor('registry payload');
            const called=ctor('ordinary payload');
            return Object.getPrototypeOf(called)===prototype && called instanceof ctor &&
                called.message==='ordinary payload' && typeof ctor==='function' && ctor.length===1 &&
                Object.getPrototypeOf(ctor)===Error && Object.getPrototypeOf(prototype)===Error.prototype &&
                !c.writable && !c.enumerable && !c.configurable && n.writable && !n.enumerable && n.configurable &&
                e instanceof ctor && e instanceof Error && e.message==='registry payload' && e.name===ctor.name &&
                Object.prototype.toString.call(prototype)==='[object Object]' &&
                Object.prototype.toString.call(e)==='[object Error]' && typeof globalThis[ctor.name]==='undefined';
        }}).join('|');
        globalThis.wasmTrapInstance=new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([{trap}])));
        WebAssembly.CompileError=WebAssembly.LinkError=WebAssembly.RuntimeError=function changed(){{throw 91;}};
        wasmDescriptorProof;
    "#
    );
    assert_eq!(eval_string(&mut runtime, &source), "true|true|true");
    let additional = runtime
        .run_script_in_realm(
            realm,
            SourceInput::from_javascript(source),
            "wasm-registry-realm.js",
        )
        .expect("additional realm pinned intrinsics");
    assert_eq!(additional.completion_string(), "true|true|true");
    runtime
        .force_gc()
        .expect("real collection over both realms");
    let probe = "(()=>{try{wasmTrapInstance.exports.trap();return false;}catch(error){return Object.getPrototypeOf(error)===wasmOriginals[2].prototype && error instanceof Error && wasmOriginals.every(ctor=>Object.getPrototypeOf(ctor)===Error);}})()";
    assert_eq!(eval_string(&mut runtime, probe), "true");
    let additional = runtime
        .run_script_in_realm(
            realm,
            SourceInput::from_javascript(probe),
            "wasm-registry-realm-after-gc.js",
        )
        .expect("additional realm trap after collection");
    assert_eq!(additional.completion_string(), "true");
}

#[test]
fn wasm_fuel_limits_starts_exports_and_repeated_imports() {
    use otter_runtime::{WorkBudget, WorkBudgetExceededAction};
    for (start, callback) in [(true, false), (false, false), (false, true)] {
        let mut rt = Runtime::builder()
            .with_web_apis()
            .work_budget(WorkBudget {
                on_exceeded: WorkBudgetExceededAction::Reject,
                max_work_units_per_turn: Some(20_000),
                ..WorkBudget::default()
            })
            .build()
            .unwrap();
        let body = if callback { "call $tick" } else { "" };
        let init = if start { "(start $spin)" } else { "" };
        let module = bytes(&format!(
            r#"(module
            (import "env" "tick" (func $tick))
            (func $spin (export "spin") (local i32)
                (loop {body} local.get 0 i32.const 1 i32.add local.tee 0
                    i32.const 50000 i32.lt_u br_if 0))
            {init})"#
        ));
        let invoke = if start {
            ""
        } else {
            "instance.exports.spin();"
        };
        let script = format!(
            r#"
            globalThis.ticks = 0;
            const m = new WebAssembly.Module(new Uint8Array([{module}]));
            try {{
                const instance = new WebAssembly.Instance(m, {{env: {{tick() {{ ticks++; }} }} }});
                {invoke}
            }} catch (e) {{ ticks = -1; }}
        "#
        );
        let err = rt
            .run_script(SourceInput::from_javascript(&script), "<wasm-fuel>")
            .unwrap_err();
        assert!(
            matches!(err, OtterError::Runtime {ref diagnostic} if diagnostic.code == "BUDGET_EXCEEDED"),
            "{err:?}"
        );
        assert_eq!(rt.budget_report().execution.budget_rejections, 1);
        let ticks = eval_string(&mut rt, "ticks").parse::<usize>().unwrap();
        if callback {
            assert!((1..50000).contains(&ticks));
        } else {
            assert_eq!(ticks, 0);
        }
    }
}

#[test]
fn interrupt_reaches_a_running_wasm_loop_without_another_import() {
    use std::time::Duration;
    let (signal, started) = std::sync::mpsc::channel();
    let mut rt = Runtime::builder()
        .with_web_apis()
        .extension_installer(RuntimeExtensionInstaller::new(move |realm| {
            let signal = signal.clone();
            realm.install_native_global_call(
                "started",
                0,
                RuntimeNativeCall::Dynamic(Arc::new(
                    move |_: &mut RuntimeNativeCtx<'_>, _: ValueWindow<'_>, _: ValueWindow<'_>| {
                        let _ = signal.send(());
                        Ok(RuntimeValue::undefined())
                    },
                )),
            )?;
            Ok(())
        }))
        .build()
        .unwrap();
    let module = bytes(
        r#"(module
        (import "env" "started" (func $started))
        (global $completed (mut i32) (i32.const 0))
        (func (export "completed") (result i32) global.get $completed)
        (func (export "spin") (local i32)
            call $started
            (loop local.get 0 i32.const 1 i32.add local.tee 0 br_if 0)
            i32.const 1 global.set $completed))"#,
    );
    eval_string(
        &mut rt,
        &format!(
            "globalThis.api = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([{module}])), {{env: {{started}}}}).exports; api.completed()"
        ),
    );
    let interrupt = rt.interrupt_handle();
    let cancel = std::thread::spawn(move || {
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        interrupt.interrupt();
    });
    let result = rt.run_script(
        SourceInput::from_javascript("api.spin()"),
        "<wasm-interrupt>",
    );
    cancel.join().unwrap();
    assert!(matches!(result, Err(OtterError::Interrupted)), "{result:?}");
    rt.interrupt_handle().reset();
    assert_eq!(eval_string(&mut rt, "api.completed()"), "0");
}

#[test]
fn webassembly_requires_binary_input_on_all_compilation_paths() {
    let mut rt = Runtime::builder().with_web_apis().build().unwrap();
    eval_string(
        &mut rt,
        r#"
        const text = new Uint8Array([40,109,111,100,117,108,101,41]); // (module)
        globalThis.rejected = 0;
        function record(error) {
            if (error instanceof WebAssembly.CompileError) rejected++;
        }
        try { new WebAssembly.Module(text); } catch (e) { record(e); }
        WebAssembly.compile(text).catch(record);
        WebAssembly.instantiate(text).catch(record);
        if (WebAssembly.validate(text)) rejected = -10;
        0
    "#,
    );
    assert_eq!(eval_string(&mut rt, "rejected"), "3");
}

#[test]
fn wasm_memory_is_charged_once_across_imports_growth_and_teardown() {
    use otter_runtime::{ResourceAccount, ResourceClass, ResourceLimits};
    const PAGE: u64 = 65536;
    let class = ResourceClass::ExternalBytes;
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(class, 2 * PAGE + PAGE / 2)
            .build(),
    );
    let current = || account.snapshot().get(class).current();
    let mut rt = Runtime::builder()
        .with_web_apis()
        .resource_account(account.clone())
        .build()
        .unwrap();
    let module = bytes(
        r#"(module
        (import "env" "memory" (memory 1 8))
        (func (export "grow") (result i32) i32.const 1 memory.grow))"#,
    );
    eval_string(
        &mut rt,
        &format!("globalThis.mod = new WebAssembly.Module(new Uint8Array([{module}])); 0"),
    );
    let initial = current();
    assert!(initial < PAGE / 2);
    let script = r#"
        globalThis.mem = new WebAssembly.Memory({initial:1, maximum:8});
        globalThis.grow = new WebAssembly.Instance(mod, {env: {memory:mem}}).exports.grow;
        grow()
    "#;
    assert_eq!(eval_string(&mut rt, script), "1");
    assert_eq!(current(), initial + 2 * PAGE);
    assert_eq!(eval_string(&mut rt, "grow()"), "-1");
    assert_eq!(
        eval_string(
            &mut rt,
            "try { mem.grow(1) } catch(e) { e instanceof RangeError }"
        ),
        "true"
    );
    assert_eq!(
        eval_string(
            &mut rt,
            "try { new WebAssembly.Memory({initial:1}) } catch(e) { e instanceof RangeError }"
        ),
        "true"
    );
    assert_eq!(current(), initial + 2 * PAGE);
    assert_eq!(account.snapshot().get(class).rejections(), 3);
    drop(rt);
    assert_eq!(current(), 0);
}

#[test]
fn wasm_memory_rolls_back_partial_instantiation_and_shares_capacity() {
    use otter_runtime::{ResourceAccount, ResourceClass, ResourceLimits};
    const PAGE: u64 = 65536;
    let class = ResourceClass::ExternalBytes;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, 2 * PAGE).build());
    let current = || account.snapshot().get(class).current();
    let build = || {
        Runtime::builder()
            .with_web_apis()
            .resource_account(account.clone())
            .build()
            .unwrap()
    };
    let mut first = build();
    let mut peer = build();
    let module = bytes("(module (memory 1) (memory 1))");
    eval_string(
        &mut first,
        &format!("globalThis.pair = new WebAssembly.Module(new Uint8Array([{module}])); 0"),
    );
    let baseline = current();
    assert!(baseline > 0 && baseline < PAGE);
    assert_eq!(
        eval_string(
            &mut first,
            "try { new WebAssembly.Instance(pair); false } catch(e) { true }"
        ),
        "true"
    );
    assert_eq!(account.snapshot().get(class).rejections(), 1);
    assert_eq!(current(), baseline);
    eval_string(
        &mut first,
        "globalThis.firstMem = new WebAssembly.Memory({initial:1}); 0",
    );
    assert_eq!(current(), baseline + PAGE);
    assert_eq!(
        eval_string(
            &mut peer,
            "try { new WebAssembly.Memory({initial:1}); false } catch(e) { e instanceof RangeError }"
        ),
        "true"
    );
    drop(first);
    assert_eq!(current(), 0);
    assert_eq!(
        eval_string(
            &mut peer,
            "globalThis.peerMem = new WebAssembly.Memory({initial:1}); peerMem.grow(1)"
        ),
        "1"
    );
    assert_eq!(current(), 2 * PAGE);
    drop(peer);
    assert_eq!(current(), 0);
}

#[test]
fn wasm_memory_invalid_limits_and_reentry_leave_store_usable() {
    let mut rt = Runtime::builder().with_web_apis().build().unwrap();
    let module = bytes(
        r#"(module
        (import "env" "callback" (func $callback))
        (func (export "run") call $callback))"#,
    );
    let script = format!(
        r#"
        const mem = new WebAssembly.Memory({{initial:0, maximum:1}});
        let refused = 0;
        function check(fn, kind) {{
            try {{ fn(); }} catch(e) {{ if (e instanceof kind) refused++; }}
        }}
        check(() => new WebAssembly.Memory({{initial:2, maximum:1}}), RangeError);
        check(() => new WebAssembly.Memory({{initial:65537}}), RangeError);
        check(() => mem.grow(-1), TypeError);
        const mod = new WebAssembly.Module(new Uint8Array([{module}]));
        new WebAssembly.Instance(mod, {{env: {{callback() {{
            check(() => mem.grow(1), WebAssembly.RuntimeError);
            check(() => mem.buffer, WebAssembly.RuntimeError);
            check(() => new WebAssembly.Memory({{initial:1}}), WebAssembly.RuntimeError);
        }} }} }}).exports.run();
        refused + ":" + mem.grow(1)
    "#
    );
    assert_eq!(eval_string(&mut rt, &script), "6:0");
}

#[test]
fn trapping_start_keeps_store_owned_wasm_memory_charged() {
    use otter_runtime::ResourceClass;
    let mut rt = Runtime::builder().with_web_apis().build().unwrap();
    let account = rt.resource_account();
    let current = || {
        account
            .snapshot()
            .get(ResourceClass::ExternalBytes)
            .current()
    };
    let module = bytes(
        "(module (memory 1 2) (func $start i32.const 1 memory.grow drop unreachable) (start $start))",
    );
    eval_string(
        &mut rt,
        &format!("globalThis.trapMod = new WebAssembly.Module(new Uint8Array([{module}])); 0"),
    );
    let baseline = current();
    assert_eq!(
        eval_string(
            &mut rt,
            "try { new WebAssembly.Instance(trapMod); false } catch(e) { e instanceof WebAssembly.RuntimeError }"
        ),
        "true"
    );
    assert_eq!(current(), baseline + 2 * 65536);
    drop(rt);
    assert_eq!(current(), 0);
}

#[test]
fn table_slots_share_external_capacity_with_memory_and_imports() {
    use otter_runtime::{ResourceAccount, ResourceClass, ResourceLimits};
    let slot = size_of::<usize>() as u64;
    let class = ResourceClass::ExternalBytes;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, 131072).build());
    let mut rt = Runtime::builder()
        .with_web_apis()
        .resource_account(account.clone())
        .build()
        .unwrap();
    let current = || account.snapshot().get(class).current();
    let module = bytes(
        r#"(module
        (import "env" "t" (table 1 10 externref))
        (func (export "grow") (result i32) ref.null extern i32.const 1 table.grow))"#,
    );
    eval_string(
        &mut rt,
        &format!("globalThis.m = new WebAssembly.Module(new Uint8Array([{module}])); 0"),
    );
    let spare = account
        .reserve_exact(class, 131072 - current() - 65536 - 3 * slot)
        .unwrap();
    assert_eq!(
        eval_string(
            &mut rt,
            r#"
        const mem = new WebAssembly.Memory({initial:1});
        const t = new WebAssembly.Table({element:"externref",initial:1,maximum:10});
        const api = new WebAssembly.Instance(m, {env:{t}}).exports;
        [t.grow(1, null),t.get(1) === null,api.grow(),t.length].join(",")
    "#
        ),
        "1,true,2,3"
    );
    assert_eq!(current(), 131072);
    assert_eq!(eval_string(&mut rt, "api.grow()"), "-1");
    assert_eq!(
        eval_string(
            &mut rt,
            "try { t.grow(1, null) } catch(e) { e instanceof RangeError }"
        ),
        "true"
    );
    assert_eq!(eval_string(&mut rt, "t.length"), "3");
    assert_eq!(account.snapshot().get(class).rejections(), 2);
    drop(spare);
    assert_eq!(eval_string(&mut rt, "t.grow(1)"), "3");
    drop(rt);
    assert_eq!(current(), 0);
}

#[test]
fn wasm_table_denial_rolls_back_module_memory() {
    use otter_runtime::{ResourceAccount, ResourceClass, ResourceLimits};
    let class = ResourceClass::ExternalBytes;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, 70000).build());
    let mut rt = Runtime::builder()
        .with_web_apis()
        .resource_account(account.clone())
        .build()
        .unwrap();
    let module = bytes("(module (memory 1) (table 4096 funcref))");
    eval_string(
        &mut rt,
        &format!("globalThis.m = new WebAssembly.Module(new Uint8Array([{module}])); 0"),
    );
    let base = account.snapshot().get(class).current();
    assert_eq!(
        eval_string(
            &mut rt,
            "try { new WebAssembly.Instance(m); false } catch(e) { true }"
        ),
        "true"
    );
    assert_eq!(account.snapshot().get(class).current(), base);
    assert_eq!(account.snapshot().get(class).rejections(), 1);
}

#[test]
fn table_growth_preserves_reference_identity_and_respects_maximum() {
    let mut rt = Runtime::builder().with_web_apis().build().unwrap();
    assert_eq!(
        eval_string(
            &mut rt,
            r#"
        const t = new WebAssembly.Table({initial:0, maximum:2, element:"externref"});
        const obj = {};
        const previous = t.grow(2, obj);
        let refused = false;
        try { t.grow(1, obj); } catch (e) { refused = e instanceof RangeError; }
        previous === 0 && t.get(0) === obj && t.get(1) === obj && refused && t.length === 2
    "#
        ),
        "true"
    );
}

#[test]
fn wasm_compilation_charges_only_the_view_and_releases_on_every_exit() {
    use otter_runtime::{ResourceAccount, ResourceClass, ResourceError, ResourceLimits};
    let class = ResourceClass::CompilationBytes;
    const LIMIT: u64 = 16 << 20;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, LIMIT).build());
    let mut rt = Runtime::builder()
        .with_web_apis()
        .resource_account(account.clone())
        .build()
        .unwrap();
    eval_string(
        &mut rt,
        r#"
        const whole = new Uint8Array([99,0,97,115,109,1,0,0,0,99]);
        const view = new Uint8Array(whole.buffer,1,8);
        const cached = new WebAssembly.Module(view);
        function checkBytes() { return WebAssembly.validate(view); }
        function constructBytes() { return new WebAssembly.Module(view) instanceof WebAssembly.Module; }
        function compileBytes() { WebAssembly.compile(view); return true; }
        function instantiateBytes() { WebAssembly.instantiate(view); return true; }
        function instantiateCompiled() { new WebAssembly.Instance(cached); return true; }
        function malformed() {
            try { new WebAssembly.Module(view.subarray(0, 7)); } catch(e) { return e instanceof WebAssembly.CompileError; }
        }
        // Materialize lazy JS bodies before narrowing the shared input limit.
        checkBytes(); constructBytes(); compileBytes(); instantiateBytes();
        instantiateCompiled(); malformed();
        0
    "#,
    );
    let mut held = account.reserve_exact(class, LIMIT - 8).unwrap();
    for name in [
        "checkBytes",
        "constructBytes",
        "compileBytes",
        "instantiateBytes",
    ] {
        let function = rt.global_function(name).unwrap();
        assert_eq!(rt.call(function, &[]).unwrap().completion_string(), "true");
        held.resize(LIMIT - 7).unwrap();
        let err = rt.call(function, &[]).unwrap_err();
        assert!(
            matches!(
                err,
                OtterError::Resource {
                    error: ResourceError::Exhausted {
                        class: ResourceClass::CompilationBytes,
                        requested: 8,
                        ..
                    }
                }
            ),
            "{name}: {err:?}"
        );
        assert_eq!(account.snapshot().get(class).current(), LIMIT - 7);
        held.resize(LIMIT - 8).unwrap();
        assert_eq!(rt.call(function, &[]).unwrap().completion_string(), "true");
        rt.release_function(function);
    }
    let malformed = rt.global_function("malformed").unwrap();
    assert_eq!(rt.call(malformed, &[]).unwrap().completion_string(), "true");
    held.resize(LIMIT).unwrap();
    let cached = rt.global_function("instantiateCompiled").unwrap();
    assert_eq!(rt.call(cached, &[]).unwrap().completion_string(), "true");
    drop(held);
    assert_eq!(account.snapshot().get(class).current(), 0);
}

#[test]
fn compiled_image_uses_one_lease_until_its_last_owner_drops() {
    use otter_runtime::{
        JitSelection, ResourceAccount, ResourceClass, ResourceError, ResourceLimits,
    };
    const LIMIT: u64 = 16 << 20;
    let class = ResourceClass::GeneratedCodeBytes;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, LIMIT).build());
    let current = || account.snapshot().get(class).current();
    let mut rt = Runtime::builder()
        .jit_selection(JitSelection::InterpreterOnly)
        .with_web_apis()
        .resource_account(account.clone())
        .build()
        .unwrap();
    let module = bytes(r#"(module (func (export "answer") (result i32) i32.const 42))"#);
    eval_string(
        &mut rt,
        &format!("globalThis.input = new Uint8Array([{module}]); WebAssembly.validate(input)"),
    );
    assert_eq!(current(), 0);
    let compile = "globalThis.compiled = new WebAssembly.Module(input); 0";
    eval_string(&mut rt, compile);
    let image = current();
    assert!(image > 0 && image < LIMIT);
    eval_string(&mut rt, "compiled = null");
    rt.force_gc().unwrap();
    assert_eq!(current(), 0);

    let mut other = account.reserve_exact(class, LIMIT - image + 1).unwrap();
    for call in [
        "new WebAssembly.Module(input)",
        "WebAssembly.compile(input)",
        "WebAssembly.instantiate(input)",
    ] {
        let result = rt.run_script(SourceInput::from_javascript(call), "denied.js");
        assert!(
            matches!(&result, Err(OtterError::Resource {error: ResourceError::Exhausted {class:ResourceClass::GeneratedCodeBytes, requested,..}}) if *requested == image),
            "{result:?}"
        );
        assert_eq!(current(), other.amount());
        assert_eq!(
            account
                .snapshot()
                .get(ResourceClass::CompilationBytes)
                .current(),
            0
        );
    }
    other.resize(LIMIT - image).unwrap();
    eval_string(&mut rt, compile);
    assert_eq!(current(), LIMIT);
    eval_string(
        &mut rt,
        "new WebAssembly.Instance(compiled); globalThis.answer = new WebAssembly.Instance(compiled).exports.answer; compiled = null",
    );
    rt.force_gc().unwrap();
    assert_eq!(current(), LIMIT);
    assert_eq!(eval_string(&mut rt, "answer()"), "42");
    drop(rt);
    assert_eq!(current(), other.amount());
    drop(other);
    assert_eq!(current(), 0);
}

#[test]
fn code_charge_distinguishes_failed_import_check_from_start_trap() {
    use otter_runtime::{JitSelection, ResourceClass};
    let mut rt = Runtime::builder()
        .jit_selection(JitSelection::InterpreterOnly)
        .with_web_apis()
        .build()
        .unwrap();
    let account = rt.resource_account();
    let current = || {
        account
            .snapshot()
            .get(ResourceClass::GeneratedCodeBytes)
            .current()
    };
    for (wat, registered) in [
        (r#"(module (import "env" "mem" (memory 2)))"#, false),
        ("(module (func $start unreachable) (start $start))", true),
    ] {
        eval_string(
            &mut rt,
            &format!(
                "globalThis.m = new WebAssembly.Module(new Uint8Array([{}])); 0",
                bytes(wat)
            ),
        );
        let charge = current();
        assert!(charge > 0);
        assert_eq!(
            eval_string(
                &mut rt,
                "try { new WebAssembly.Instance(m, {env:{mem:new WebAssembly.Memory({initial:1})}}); false } catch(e) { true }"
            ),
            "true"
        );
        eval_string(&mut rt, "m = null");
        rt.force_gc().unwrap();
        assert_eq!(current(), if registered { charge } else { 0 });
    }
    drop(rt);
    assert_eq!(current(), 0);
}

#[test]
fn wasm_import_type_check_uses_sizes_after_the_last_getter() {
    let mut rt = Runtime::builder().with_web_apis().build().unwrap();
    let module = bytes(
        r#"(module
        (import "env" "mem" (memory 2))
        (import "env" "callback" (func)))"#,
    );
    let source = format!(
        r#"
        const mem = new WebAssembly.Memory({{initial:1}});
        const m = new WebAssembly.Module(new Uint8Array([{module}]));
        let reads = 0;
        new WebAssembly.Instance(m, {{env: {{
            mem,
            get callback() {{ reads++; mem.grow(1); return () => 0; }}
        }} }});
        reads
    "#
    );
    assert_eq!(eval_string(&mut rt, &source), "1");
}

#[test]
fn imported_javascript_shares_the_wasm_budget_and_cannot_swallow_cancellation() {
    use otter_runtime::{WorkBudget, WorkBudgetExceededAction};
    use std::time::Duration;

    let module = bytes(
        r#"(module
        (import "env" "run" (func $run))
        (global $completed (mut i32) (i32.const 0))
        (func (export "completed") (result i32) global.get $completed)
        (func (export "invoke")
            call $run
            i32.const 1 global.set $completed))"#,
    );
    for cancel in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut rt = Runtime::builder()
            .with_web_apis()
            .work_budget(WorkBudget {
                on_exceeded: WorkBudgetExceededAction::Reject,
                max_work_units_per_turn: (!cancel).then_some(20000),
                ..WorkBudget::default()
            })
            .extension_installer(RuntimeExtensionInstaller::new(move |realm| {
                let tx = tx.clone();
                realm.install_native_global_call(
                    "entered",
                    0,
                    RuntimeNativeCall::Dynamic(Arc::new(
                        move |_: &mut RuntimeNativeCtx<'_>,
                              _: ValueWindow<'_>,
                              _: ValueWindow<'_>| {
                            let _ = tx.send(());
                            Ok(RuntimeValue::undefined())
                        },
                    )),
                )?;
                Ok(())
            }))
            .build()
            .unwrap();
        eval_string(
            &mut rt,
            &format!(
                r#"
            globalThis.caught=0;
            globalThis.calls=0;
            function run(){{
                calls++;
                if(calls>1) return;
                try {{
                    entered();
                    for(let i=0;i<100000000;i++){{}}
                }} catch(e) {{ caught++; }}
            }}
            globalThis.api=new WebAssembly.Instance(
                new WebAssembly.Module(new Uint8Array([{module}])),{{env:{{run}}}}
            ).exports;
            api.completed()
        "#
            ),
        );
        let interrupt = rt.interrupt_handle();
        let worker = cancel.then(|| {
            std::thread::spawn(move || {
                rx.recv_timeout(Duration::from_secs(10)).unwrap();
                interrupt.interrupt();
            })
        });
        let result = rt.run_script(
            SourceInput::from_javascript("try { api.invoke() } catch(e) { caught++ }"),
            "nested.js",
        );
        if let Some(worker) = worker {
            worker.join().unwrap();
            assert!(matches!(result, Err(OtterError::Interrupted)), "{result:?}");
            rt.interrupt_handle().reset();
        } else {
            assert!(
                matches!(result,Err(OtterError::Runtime{ref diagnostic}) if diagnostic.code=="BUDGET_EXCEEDED"),
                "{result:?}"
            );
            assert_eq!(rt.budget_report().execution.budget_rejections, 1);
        }
        assert_eq!(
            eval_string(&mut rt, "[calls,caught,api.completed()].join(',')"),
            "1,0,0"
        );
        assert_eq!(
            eval_string(
                &mut rt,
                "api.invoke();[calls,caught,api.completed()].join(',')"
            ),
            "2,0,1"
        );
    }
}
