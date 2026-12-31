//! Physical arity and strict arguments identity across Graph inlining.
//!
//! # Contents
//! - Verify forwarding from the physical frame for both canonical apply methods.
//! - Observe the installed generation, its actual-count read and deopt recipes.
//! - Change arity without losing the generation, then break both an inlined
//!   arithmetic assumption and the caller's target under moving collection.
//!
//! # Invariants
//! A strict object has its original elements, restricted callee and iterator.
//! Reconstructing an inline chain never repeats a coercion or a throw.
//!
//! # See also
//! - `otter_jit::graph::arguments` decides which identities are virtual.
//! - `otter_vm::deopt` describes the shared physical activation recipe.

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

#[path = "support/collecting_deopt.rs"]
mod collecting_deopt;
use collecting_deopt::runtime_with_gc_switch;
use otter_runtime::{JitArtifactFileName, JitDebugEvent, SourceInput};

const WARM: &str = r#"
function sink(xs) { return xs.length; }
function strictArgs(a, b) { "use strict"; return sink(arguments); }
function readPlus(xs, n) { return (n + 1) + xs.length; }
function strictPlus(a, b) { "use strict"; return readPlus(arguments, a); }
// First earn the compact generation, then cover its deferred calls.
let total = 0;
for (let i = 0; i < 40000; i++) {
    total += strictArgs(i, 2);
    total += strictPlus(3, 4);
}
total;
"#;

const MISS: &str = r#"
armMovingGc();
let conversions = 0;
const marker = {n: 91, valueOf() { conversions++; return 8; }};
const answer = strictPlus(marker, marker, 4);
sink = function(xs) {
    let restricted = false;
    try { xs.callee; } catch (e) { restricted = e instanceof TypeError; }
    return [xs.length, xs[0] === xs[1], xs[0].n, restricted, [...xs][2]];
};
const restored = strictArgs(marker, marker, 17);
JSON.stringify([answer, conversions, restored]);
"#;

fn installed_graph<'a>(
    artifacts: &'a otter_runtime::JitArtifactBatch,
    installed: &[otter_vm::JitCodeGenerationSnapshot],
    name: &str,
    recipe: &str,
) -> (u64, &'a str) {
    let bundle = artifacts
        .bundles()
        .iter()
        .find(|b| {
            b.manifest().function_name() == name
                && b.file(JitArtifactFileName::OptimizedIr).is_some()
                && installed
                    .iter()
                    .any(|g| g.current_entry && g.code_object_id == b.manifest().code_object_id())
        })
        .unwrap_or_else(|| panic!("missing installed graph for {name}"));
    let ir = std::str::from_utf8(
        bundle
            .file(JitArtifactFileName::OptimizedIr)
            .unwrap()
            .contents(),
    )
    .unwrap();
    let deopt =
        std::str::from_utf8(bundle.file(JitArtifactFileName::Deopt).unwrap().contents()).unwrap();
    assert!(deopt.contains(recipe), "{name}: {deopt}");
    (bundle.manifest().code_object_id(), ir)
}

fn assert_no_exits(events: &[JitDebugEvent], selected: &[u64]) {
    for event in events {
        if let JitDebugEvent::EnteredGenerationDeopt {
            callee_code_object_id,
            ..
        } = event
        {
            assert!(!selected.contains(callee_code_object_id), "{event:?}");
        }
    }
}

#[test]
fn strict_arguments_recover_on_entry_and_inlined_exits() {
    let mut runtime = runtime_with_gc_switch(1);
    let warm = runtime
        .run_script(SourceInput::from_javascript(WARM), "strict-arguments:warm")
        .unwrap();
    assert_eq!(warm.completion_string(), "320000");
    let artifacts = warm.jit_artifacts().unwrap();
    let installed = runtime.jit_code_generation_snapshot();
    let selected = ["strictArgs", "strictPlus"].map(|name| {
        let (id, ir) = installed_graph(artifacts, &installed, name, "strictArguments");
        assert!(
            ir.contains("LoadArgumentCount")
                && !ir.contains("LoadWindow(")
                && !ir.contains("Generic { pc: 0")
                && !ir.contains("CheckShapes")
                && !ir.contains("CheckStackHeadroom"),
            "{name}: {ir}"
        );
        id
    });
    let arities = "JSON.stringify([strictArgs(),strictArgs(1),strictArgs(1,2),strictArgs(0,1,2,3,4,5,6,7,8,9)])";
    let varied = runtime
        .run_script(
            SourceInput::from_javascript(arities),
            "strict-arguments:arity",
        )
        .unwrap();
    assert_eq!(varied.completion_string(), "[0,1,2,10]");
    assert_no_exits(varied.jit_debug_report().unwrap().events(), &selected);
    let current = runtime.jit_code_generation_snapshot();
    assert!(selected.iter().all(|id| {
        current
            .iter()
            .any(|g| g.current_entry && g.code_object_id == *id)
    }));
    let miss = runtime
        .run_script(SourceInput::from_javascript(MISS), "strict-arguments:exit")
        .unwrap();
    assert_eq!(miss.completion_string(), "[12,1,[3,true,91,true,17]]");
    let events = miss.jit_debug_report().unwrap().events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            JitDebugEvent::InlineDeoptFrame {
                index: 1,
                total: 2,
                ..
            }
        )),
        "{events:?}"
    );
}

#[test]
fn apply_uses_the_physical_window_and_recovers_the_right_list_on_replacement() {
    let mut runtime = runtime_with_gc_switch(1);
    let warm = runtime.run_script(SourceInput::from_javascript(r#"
function sink(a,b) { "use strict"; return this.base + arguments.length + (a || 0); }
const recv = {base: 5};
let apply = Reflect.apply;
function strictDirect(a,b) { "use strict"; return Reflect.apply(sink,recv,arguments); }
function strictAlias(a,b) { "use strict"; const list = arguments; const z = apply(sink,recv,list); return z+1; }
function strictLocal(a,b) { "use strict"; const list = arguments; const z = sink.apply(recv,list); return z+2; }
function restDirect(a,...list) { return Reflect.apply(sink,recv,list); }
function restLocal(a,...list) { return sink.apply(recv,list); }
let total = 0;
for (let i = 0; i < 48000; i++) {
  total += strictDirect(1,2) + strictAlias(1,2) + strictLocal(1,2) + restDirect(1,2) + restLocal(1,2);
}
JSON.stringify([total,strictDirect(),strictDirect(1),strictAlias(1,2,3),strictLocal(1,2,3,4),restDirect(1),restLocal(1,2,3,4)]);
"#), "apply:install").unwrap();
    assert_eq!(warm.completion_string(), "[2064000,5,7,10,12,5,10]");
    let installed = runtime.jit_code_generation_snapshot();
    let artifacts = warm.jit_artifacts().unwrap();
    let selected = [
        "strictAlias",
        "strictDirect",
        "strictLocal",
        "restDirect",
        "restLocal",
    ]
    .map(|name| {
        let rest = name.starts_with("rest");
        let recipe = if rest { "restArray" } else { "strictArguments" };
        let (id, ir) = installed_graph(artifacts, &installed, name, recipe);
        let skip = if rest { "skip: 1" } else { "skip: 0" };
        assert!(
            ir.contains("CheckCellValue")
                && ir.contains("CheckArgumentsElided")
                && ir.contains("CallForward")
                && ir.contains(skip)
                && !ir.contains("LoadWindow(")
                && !ir.contains("NewRestArray")
                && !ir.contains("CallApplyArray"),
            "{name}: {ir}"
        );
        id
    });
    let varied = runtime.run_script(SourceInput::from_javascript(r#"
        armMovingGc();
        JSON.stringify([strictDirect(4,5), strictAlias(6), strictLocal(), restDirect(), restLocal(9,1,2,3)]);
    "#), "apply:arity").unwrap();
    assert_eq!(varied.completion_string(), "[11,13,7,5,9]");
    assert_no_exits(varied.jit_debug_report().unwrap().events(), &selected);
    let miss = runtime.run_script(SourceInput::from_javascript(r#"
        const marker = {key: 19};
        let calls = 0;
        function observe(target, self, xs) {
            ++calls;
            return [target === sink, self === recv, Array.isArray(xs), xs.length, xs[0] === marker, xs[0].key];
        }
        apply = function(t,r,xs) { ++calls; return xs[0] === marker ? 30 : -1; };
        const fromAlias = strictAlias(marker, 2);
        Reflect.apply = observe;
        const direct = strictDirect(marker, 4, 5);
        const rest = restDirect(0, marker, 2);
        sink.apply = function(r, xs) { ++calls; return this === sink && r === recv && xs[0] === marker ? xs.length : -1; };
        JSON.stringify([fromAlias,direct,rest,strictLocal(marker),restLocal(0,marker,2,3),calls]);
    "#), "apply:replace").unwrap();
    assert_eq!(
        miss.completion_string(),
        "[31,[true,true,false,3,true,19],[true,true,true,2,true,19],3,3,5]"
    );
}

#[test]
fn apply_identity_does_not_classify_the_function_it_invokes() {
    let mut runtime = runtime_with_gc_switch(1);
    let source = r#"
        function sink(a, b) { "use strict"; return this.base + a + b; }
        const recv = {base: 5};
        function direct(a, b) { return Reflect.apply(sink, recv, [a,b]); }
        function local(a, b) { return sink.apply(recv, [a,b]); }
        let n = 0;
        for (let i = 0; i < 12000; i++) n += direct(1,2) + local(3,4);
        n;
    "#;
    let warm = runtime
        .run_script(SourceInput::from_javascript(source), "apply:literal")
        .unwrap();
    assert_eq!(warm.completion_string(), "240000");
    let installed = runtime.jit_code_generation_snapshot();
    for name in ["direct", "local"] {
        let (_, ir) = installed_graph(
            warm.jit_artifacts().unwrap(),
            &installed,
            name,
            "fixedArray",
        );
        assert!(
            ir.contains("CheckCellValue") && ir.contains("CallJs") && ir.contains("plan: Generic"),
            "{ir}"
        );
    }
    let miss = r#"
        armMovingGc();
        let calls = 0;
        const mark = {v: 17};
        Reflect.apply = function(target, self, xs) {
            ++calls;
            return [target === sink, self === recv, xs[0] === xs[1], xs[1].v];
        };
        JSON.stringify([direct(mark, mark), calls]);
    "#;
    let result = runtime
        .run_script(SourceInput::from_javascript(miss), "apply:literal-exit")
        .unwrap();
    assert_eq!(result.completion_string(), "[[true,true,true,17],1]");
}
