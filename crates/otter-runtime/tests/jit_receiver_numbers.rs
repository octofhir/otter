//! Installed numeric constructor projection and its pre-construct exit.
//!
//! # Contents
//! - A standalone function writes a tagged parameter and merges two branch updates.
//!
//! # Invariants
//! - The installed graph must guard the argument at construction and avoid an
//!   allocation on a hit. A wrong-type exit preserves the evaluated object.
//!
//! # See also
//! - `otter-jit/src/graph/receiver_numbers.rs` proves the checked projection.

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use otter_runtime::{JitArtifactFileName, JitDebugEvent, JitDebugRequest, Runtime, SourceInput};

#[test]
fn checked_receiver_fields_merge_and_wrong_type_resumes_before_construction() {
    let mut runtime = Runtime::builder()
        .jit_compile_threads(0)
        .jit_debug(JitDebugRequest::artifacts().with_events(true))
        .build()
        .unwrap();
    let script = r#""use strict";
function createBuilder() {
    function Point(x) { this.x = x; this.y = 0.25; }
    const seed = new Point(0.25);
    return function build(x) {
        const p = new Point(x);
        if (x < 1) p.x = x + 0.5;
        if (x > 1.5) p.x = x + 0.75;
        return p.x + p.y;
    };
}
const makePoint = createBuilder();
let total = 0;
for (let i = 0; i < 32000; i++) total += makePoint((i % 8) * 0.25);
total;"#;
    let result = runtime
        .run_script(SourceInput::from_javascript(script), "receiver:install")
        .unwrap();
    assert_eq!(result.completion_string(), "47000");
    let installed = runtime.jit_code_generation_snapshot();
    let bundle = result
        .jit_artifacts()
        .unwrap()
        .bundles()
        .iter()
        .find(|bundle| {
            bundle.manifest().function_name() == "build"
                && bundle.file(JitArtifactFileName::OptimizedIr).is_some()
                && installed.iter().any(|g| {
                    g.current_entry && g.code_object_id == bundle.manifest().code_object_id()
                })
        })
        .expect("installed standalone builder");
    let id = bundle.manifest().code_object_id();
    let text = |file| std::str::from_utf8(bundle.file(file).unwrap().contents()).unwrap();
    let ir = text(JitArtifactFileName::OptimizedIr);
    assert!(
        ir.contains("result=virtual")
            && ir.contains("CheckReceiverPlan")
            && !ir.contains("NewReceiver"),
        "{ir}"
    );
    assert_eq!(ir.matches("CheckedTaggedToFloat64").count(), 1, "{ir}");
    assert_eq!(ir.matches("Select(").count(), 2, "{ir}");
    assert!(
        ir.find("CheckedTaggedToFloat64").unwrap() < ir.find("CheckReceiverPlan").unwrap(),
        "{ir}"
    );

    let bytecode = text(JitArtifactFileName::Bytecode);
    let construct = bytecode
        .lines()
        .find(|line| line.contains(" New ["))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let deopt: serde_json::Value = serde_json::from_str(text(JitArtifactFileName::Deopt)).unwrap();
    assert!(
        deopt["exits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|exit| exit["reason"] == "typeMismatch"
                && exit["resumePcs"] == serde_json::json!([construct])),
        "{deopt}"
    );
    runtime.force_gc().unwrap();
    let numbers = runtime
        .run_script(
            SourceInput::from_javascript(
                "JSON.stringify([makePoint(-0), Number.isNaN(makePoint(NaN)), makePoint(2)]);",
            ),
            "receiver:numbers",
        )
        .unwrap();
    assert_eq!(numbers.completion_string(), "[0.75,true,3]");
    assert!(!numbers.jit_debug_report().unwrap().events().iter().any(|event|matches!(
        event, JitDebugEvent::EnteredGenerationDeopt{callee_code_object_id,..} if *callee_code_object_id==id
    )));
    let miss = runtime
        .run_script(
            SourceInput::from_javascript(
                r#"let calls = 0;
const result = makePoint({ valueOf() { ++calls; return 2; } });
JSON.stringify([result, calls]);"#,
            ),
            "receiver:miss",
        )
        .unwrap();
    assert_eq!(miss.completion_string(), "[3,3]");
    assert!(miss.jit_debug_report().unwrap().events().iter().any(|event| matches!(
        event,JitDebugEvent::EnteredGenerationDeopt{callee_code_object_id,..} if *callee_code_object_id==id
    )));
}
