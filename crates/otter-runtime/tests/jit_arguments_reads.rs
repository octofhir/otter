//! Proven local arguments reads across interpreter and generated activations.
//!
//! # Contents
//! - Tier parity for local aliases across interpreter, Template and
//!   production tiering.
//! - Cold materialization preserves getter mutations and the iterator intrinsic.
//! - Mapped reads follow live context slots before and after an indexed miss.
//!
//! # Invariants
//! - Every tier produces the interpreter's result for the same source.
//! - Heap arguments remain valid through allocations in a live activation.
//!
//! # See also
//! - `otter-difftest/corpus/arguments_local_reads.js` covers escape and key cases.

use otter_runtime::{JitSelection, Runtime, SourceInput};

#[test]
fn local_arguments_reads_keep_tier_parity_and_preserve_cold_identity() {
    let source = r#"
function sumArguments() {
    var a = arguments, sum = 0;
    for (var i = 0; i < a.length; ++i) sum += a[i].n;
    return sum;
}
var coldKey = -1;
function coldArguments() {
    var a = arguments;
    var first = a[coldKey];
    return first + a[0].n + a.length;
}
Object.defineProperty(Object.prototype, '-1', {
    configurable: true,
    get: function() { this[0] = { n: 31 }; this.length = 9; return 7; }
});
var sum = 0, cold;
for (var i = 0; i < 1500; ++i) {
    sum += sumArguments({ n: i }, { n: 3 });
    cold = coldArguments({ n: i });
}
delete Object.prototype['-1'];
sum + ':' + cold;
"#;
    for selection in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let mut runtime = Runtime::builder().jit_selection(selection).build().unwrap();
        let result = runtime
            .run_script(SourceInput::from_javascript(source), "arguments-reads.js")
            .unwrap();
        assert_eq!(result.completion_string(), "1128750:47", "{selection:?}");
    }
}

#[test]
fn restored_arguments_keep_the_original_iterator_intrinsic() {
    let mut source = Runtime::builder().build().unwrap();
    let snapshot = source.capture_isolate_snapshot().unwrap();
    let mut restored = Runtime::from_isolate_snapshot(&snapshot).unwrap();
    restored.force_gc().unwrap();
    let result = restored
        .run_script(
            SourceInput::from_javascript(
                r#"
        var original = Array.prototype.values;
        Array.prototype.values = function replacement() {};
        function readIterator() { return arguments[Symbol.iterator] === original; }
        readIterator(1, 2);
    "#,
            ),
            "restored-arguments.js",
        )
        .unwrap();
    assert_eq!(result.completion_string(), "true");
}

#[test]
fn mapped_indices_keep_live_parameters_and_materialize_once() {
    let source = include_str!("../../otter-difftest/corpus/mapped_argument_reads.js");
    for selection in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let mut runtime = Runtime::builder()
            .jit_selection(selection)
            .jit_compile_threads(0)
            .build()
            .unwrap();
        let result = runtime
            .run_script(SourceInput::from_javascript(source), "mapped-reads.js")
            .unwrap();
        assert_eq!(
            result.completion_string(),
            "[55350,null,87,29,35,null,[8,9,17,43,30,20,42],30,1,41,1,90,24,24,39]",
            "{selection:?}"
        );
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn installed_mapped_selector_resumes_a_prototype_getter_with_its_context() {
    use otter_runtime::{JitArtifactFileName, JitDebugEvent, JitDebugRequest};
    let mut runtime = Runtime::builder()
        .jit_compile_threads(0)
        .jit_debug(JitDebugRequest::artifacts().with_events(true))
        .build()
        .unwrap();
    let warm = r#"
function mappedIndex(a,b,k) {
    const list = arguments;
    a = 11;
    b = 22;
    const x = list[k];
    return x + a + list.length;
}
let total = 0;
for (let i=0; i<20000; i++) total += mappedIndex(1, 2, i & 1);
total;
    "#;
    let result = runtime
        .run_script(SourceInput::from_javascript(warm), "mapped:install")
        .unwrap();
    assert_eq!(result.completion_string(), "610000");
    let installed = runtime.jit_code_generation_snapshot();
    let bundle = result
        .jit_artifacts()
        .unwrap()
        .bundles()
        .iter()
        .find(|b| {
            b.manifest().function_name() == "mappedIndex"
                && b.file(JitArtifactFileName::OptimizedIr).is_some()
                && installed
                    .iter()
                    .any(|g| g.current_entry && g.code_object_id == b.manifest().code_object_id())
        })
        .expect("installed mapped selector");
    let ir = std::str::from_utf8(
        bundle
            .file(JitArtifactFileName::OptimizedIr)
            .unwrap()
            .contents(),
    )
    .unwrap();
    assert!(
        ir.contains("LoadActualArgument") && ir.contains("Select(") && !ir.contains("Generic {"),
        "{ir}"
    );
    let id = bundle.manifest().code_object_id();
    runtime.force_gc().unwrap();
    let miss = r#"
let saved, hits = 0;
Object.defineProperty(Object.prototype, "-7", {
    configurable: true,
    get() {
        ++hits;
        saved = this;
        this[0] = 19;
        this.length = 41;
        return 7;
    }
});
const answer = mappedIndex(1,2,-7);
delete Object.prototype["-7"];
JSON.stringify([answer, hits, saved[0], saved.length]);
    "#;
    let result = runtime
        .run_script(SourceInput::from_javascript(miss), "mapped:miss")
        .unwrap();
    assert_eq!(result.completion_string(), "[67,1,19,41]");
    let events = result.jit_debug_report().unwrap().events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e,JitDebugEvent::EnteredGenerationDeopt {
        callee_code_object_id,..} if *callee_code_object_id == id)),
        "{events:?}"
    );
}
