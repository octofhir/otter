//! Nested constructor receivers recovered from an installed graph.
//!
//! # Contents
//! - Compare a pair of aliases with two independently allocated children.
//! - Compare a native group fit with forced pre-publication exits.
//! - Read the installed generation's dense recipes before forcing a type exit.
//!
//! # Invariants
//! - The parent is the sole live register holding the nested objects.
//! - Moving collection can occur at any allocation during reconstruction.
//! - Each child recipe precedes its parent and the coercion runs once.
//!
//! # See also
//! - `otter-jit/src/graph/receiver_state.rs` closes receiver snapshots.

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[path = "support/collecting_deopt.rs"]
mod collecting_deopt;
use otter_runtime::{JitArtifactFileName, JitDebugEvent, SourceInput};

const WARM: &str = r#"
"use strict";
const builders=(function(){
    function Child(v) { this.v = v; }
    function Pair(first, second) { this.a = first; this.b = second; }
    const seed = new Pair(new Child(1), new Child(2));
    function nested(x) {
        const a = new Child(1);
        const p = new Pair(a, a);
        const k = x + 1;
        return p.a.v + p.b.v + k;
    }
    function distinct(x) {
        const p = new Pair(new Child(1), new Child(2));
        const k = x + 1;
        return p.a.v + p.b.v + k;
    }
    for(let j=0;j<5000;j++){const a=new Child(1); new Pair(a,a);}
    let sum=0;
    // Keep the driver polymorphic so it exercises the standalone entries.
    const subjects = [nested, distinct];
    for (let i=0;i<120000;i++) {
        const subject = subjects[i & 1];
        sum += subject((i >> 1) & 3);
    }
    return {sum,nested,distinct};
})();
builders.sum;
"#;

const EXIT: &str = r#"
armMovingGc();
let calls=0;
const trigger={valueOf(){ ++calls; return "x"; }};
JSON.stringify([builders.nested(trigger),builders.distinct(trigger),calls]);
"#;

#[test]
fn nested_recipes_preserve_sharing_and_distinct_children_during_collection() {
    for stride in 1..=16 {
        let mut runtime = collecting_deopt::runtime_with_gc_switch(stride);
        let result = runtime
            .run_script(SourceInput::from_javascript(WARM), "nested:install")
            .unwrap();
        assert_eq!(result.completion_string(), "600000");
        let installed = runtime.jit_code_generation_snapshot();
        let mut ids = Vec::new();
        for (name, count, second) in [("nested", 2, "0"), ("distinct", 3, "1")] {
            let bundle = result
                .jit_artifacts()
                .unwrap()
                .bundles()
                .iter()
                .find(|b| {
                    b.manifest().function_name() == name
                        && b.file(JitArtifactFileName::OptimizedIr).is_some()
                        && installed.iter().any(|g| {
                            g.current_entry && g.code_object_id == b.manifest().code_object_id()
                        })
                })
                .unwrap_or_else(|| panic!("missing {name}"));
            ids.push(bundle.manifest().code_object_id());
            let ir = std::str::from_utf8(
                bundle
                    .file(JitArtifactFileName::OptimizedIr)
                    .unwrap()
                    .contents(),
            )
            .unwrap();
            assert_eq!(ir.matches("result=virtual").count(), count, "{ir}");
            let deopt: serde_json::Value =
                serde_json::from_slice(bundle.file(JitArtifactFileName::Deopt).unwrap().contents())
                    .unwrap();
            let state = deopt["frameStates"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["virtualObjects"].as_array().unwrap().len() == count)
                .unwrap_or_else(|| panic!("{name} {deopt}"));
            let fields = state["virtualObjects"][count - 1]["fields"]
                .as_array()
                .unwrap();
            assert_eq!(fields.len(), 2);
            for (field, target) in fields.iter().zip(["0", second]) {
                assert_eq!(field["locationKind"], "virtualObject");
                assert_eq!(field["locationValue"], target);
            }
        }
        let result = runtime
            .run_script(SourceInput::from_javascript(EXIT), "nested:exit")
            .unwrap();
        assert_eq!(
            result.completion_string(),
            r#"["2x1","3x1",2]"#,
            "stride {stride}"
        );
        let events = result.jit_debug_report().unwrap().events();
        for id in ids {
            assert!(
                events.iter().any(|event| matches!(event,
                    JitDebugEvent::EnteredGenerationDeopt { callee_code_object_id, .. }
                    if *callee_code_object_id == id
                )),
                "missing exit for {id} at stride {stride}"
            );
        }
    }
}

const CONDITIONAL: &str = r#"
"use strict";
const subject = (function () {
    function Child(x) { this.v = x; }
    function Pair(a, b) { this.a = a; this.b = b; }
    const seed = new Pair(new Child(1), new Child(2));
    function same(keep) {
        const a = new Child(1);
        const pair = new Pair(a, a);
        if (keep) return pair;
        return pair.a.v + pair.b.v;
    }
    function distinct(keep) {
        const pair = new Pair(new Child(1),new Child(2));
        if (keep) return pair;
        return pair.a.v + pair.b.v;
    }
    for (let i=0;i<5000;i++) { const c=new Child(1); new Pair(c,c); }
    const subjects = [same, distinct];
    let sum=0;
    for (let i=0;i<120000;i++) {
        const fn = subjects[i & 1];
        const keep = (i & 254) === 0;
        const value = fn(keep);
        sum += keep ? value.a.v + value.b.v : value;
    }
    return {sum, same, distinct, Pair, Child};
})();
subject.sum;
"#;

const READ_GROUP: &str = r#"
(function () {
    const a = subject.same(true), b = subject.distinct(true);
    a.a.v = 8;
    b.a.v = 9;
    return JSON.stringify([a.a === a.b, b.a !== b.b, a.b.v, b.b.v, a.a !== b.a,
        Object.getPrototypeOf(a) === subject.Pair.prototype,
        Object.getPrototypeOf(b.b) === subject.Child.prototype]);
})();
"#;

#[test]
fn conditional_group_publishes_once_or_recovers_all_members_at_return() {
    use otter_vm::native_abi::{ExitAction, ExitReason};

    for stride in 1..=16 {
        let mut runtime = collecting_deopt::runtime_with_gc_switch(stride);
        let result = runtime
            .run_script(SourceInput::from_javascript(CONDITIONAL), "group:install")
            .unwrap();
        assert_eq!(result.completion_string(), "300000");
        let installed = runtime.jit_code_generation_snapshot();
        let mut ids = Vec::new();
        for (name, count, second) in [("same", 2, "0"), ("distinct", 3, "1")] {
            let bundle = result
                .jit_artifacts()
                .unwrap()
                .bundles()
                .iter()
                .find(|b| {
                    b.manifest().function_name() == name
                        && b.file(JitArtifactFileName::OptimizedIr).is_some()
                        && installed.iter().any(|g| {
                            g.current_entry && g.code_object_id == b.manifest().code_object_id()
                        })
                })
                .unwrap_or_else(|| panic!("missing {name}"));
            let text = |file| std::str::from_utf8(bundle.file(file).unwrap().contents()).unwrap();
            let ir = text(JitArtifactFileName::OptimizedIr);
            assert_eq!(ir.matches("result=partial").count(), count, "{ir}");
            assert_eq!(ir.matches("CheckReceiverPlan").count(), count, "{ir}");
            assert_eq!(ir.matches("MaterializeReceiver").count(), 1, "{ir}");
            assert!(!ir.contains("NewReceiver"), "{ir}");
            let deopt: serde_json::Value =
                serde_json::from_str(text(JitArtifactFileName::Deopt)).unwrap();
            let exit = deopt["exits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["reason"] == "receiverAllocationMiss")
                .unwrap();
            let pc = exit["resumePcs"][0].as_u64().unwrap() as u32;
            ids.push((bundle.manifest().code_object_id(), pc));
            let state = &deopt["frameStates"][exit["frameStateId"].as_u64().unwrap() as usize];
            let objects = state["virtualObjects"].as_array().unwrap();
            assert_eq!(objects.len(), count);
            let fields = &objects[count - 1]["fields"];
            assert_eq!(fields[0]["locationValue"], "0");
            assert_eq!(fields[1]["locationValue"], second);
        }
        for force_miss in [false, true] {
            let source = if force_miss {
                format!("armMovingGc();{READ_GROUP}")
            } else {
                READ_GROUP.to_owned()
            };
            let read = runtime
                .run_script(SourceInput::from_javascript(&source), "group:read")
                .unwrap();
            assert_eq!(
                read.completion_string(),
                "[true,true,8,2,true,true,true]",
                "stride {stride}, forced {force_miss}"
            );
            for &(id, pc) in &ids {
                let exits = read
                    .jit_debug_report()
                    .unwrap()
                    .events()
                    .iter()
                    .filter(|event| {
                        matches!(
                            event, JitDebugEvent::EnteredGenerationDeopt {
                                callee_code_object_id, callee_resume_pc,
                                exit_reason: ExitReason::ReceiverAllocationMiss,
                                exit_action: ExitAction::Resume, ..
                            } if *callee_code_object_id == id && *callee_resume_pc == pc
                        )
                    })
                    .count();
                assert_eq!(
                    exits,
                    usize::from(force_miss),
                    "stride {stride} generation {id}, forced {force_miss}"
                );
            }
        }
    }
}
