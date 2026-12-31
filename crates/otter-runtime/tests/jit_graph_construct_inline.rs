//! Inlined constructors: receivers allocated in the caller's graph.
//!
//! # Contents
//! - Hot `new` sites of plain constructors whose bodies the graph tier
//!   splices into the caller, with the receiver allocated in place.
//! - Mid-body deopts, Object returns, a throw out of the spliced body and a
//!   replaced `prototype`, each against the interpreter oracle.
//!
//! # Invariants
//! - A spliced constructor resumes as a construct activation: a non-Object
//!   return completes with its receiver, an Object return replaces it.
//! - A replaced prototype fails the receiver proof and resumes the `new`.
//! - Both callers earn expansion before the exceptional inputs. The throw
//!   reconstructs the exact constructor frame under its optimized caller.
//! - Every tier returns the interpreter's completion.

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use otter_runtime::{
    JitDebugEvent, JitDebugRequest, JitDebugTier, JitSelection, Runtime, SourceInput,
};

const SOURCE: &str = r#"
function Pair(car, cdr) { this.car = car; this.cdr = cdr; }
function Sum(a, b) { this.a = a; this.b = a + b; }
function Swap(a) { this.a = a; if (a === 1777) return { swapped: a }; }
function Fail(a) { this.a = a; if (a === 1500) throw new Error("fail " + a); this.b = 1; }
function Late(a) { this.k = a; }
function build(i) {
  const pair = new Pair(i, null);
  const sum = new Sum(i, i < 1900 ? i : "s" + i);
  const swap = new Swap(i);
  const late = new Late(i);
  return [pair.car, sum.b, swap.a, swap.swapped, late.k, late.extra, Object.keys(sum).join()].join("|");
}
function failing(i) { return new Fail(i).b; }
// Reach the deferred sites through function entries. No training loop can
// absorb either caller, and none of the exceptional cases has run yet.
Array(6400).fill(0).forEach(build);
Array(19500).fill(0).forEach(failing);
let log = [];
for (let i = 0; i < 2600; i++) {
  if (i === 2100) Late.prototype.extra = "proto";
  if (i === 2300) Late.prototype = { extra: "replaced" };
  let line = build(i);
  try { line += "|" + failing(i); } catch (e) { line += "|" + e.message; }
  if (i % 211 === 0 || [1500, 1777, 1899, 1900, 2100, 2300].includes(i)) log.push(line);
}
log.join("\n");
"#;

fn run(selection: JitSelection) -> String {
    let mut runtime = Runtime::builder()
        .jit_compile_threads(0)
        .jit_selection(selection)
        .jit_debug(JitDebugRequest::events())
        .build()
        .expect("runtime");
    let result = runtime
        .run_script(
            SourceInput::from_javascript(SOURCE.to_string()),
            "jit-graph-construct-inline.js",
        )
        .expect("construct inline matrix");
    let completion = result.completion_string().to_owned();
    if matches!(selection, JitSelection::InterpreterOnly) {
        return completion;
    }
    let report = result.jit_debug_report().expect("events enabled");
    let names: std::collections::BTreeMap<u32, String> = report
        .events()
        .iter()
        .filter_map(|event| match event {
            JitDebugEvent::CompilePrepared {
                function_id,
                function_name,
                ..
            } => Some((*function_id, function_name.clone())),
            _ => None,
        })
        .collect();
    let name = |id: &u32| names.get(id).map(String::as_str);
    let mut splices = std::collections::BTreeMap::<_, std::collections::BTreeSet<_>>::new();
    for event in report.events() {
        if let JitDebugEvent::InlineLowered {
            function_id,
            code_object_id,
            parent_function_id,
            callee_function_id,
            depth: 1,
            tier: JitDebugTier::Optimizing,
            ..
        } = event
            && function_id == parent_function_id
            && let (Some(caller), Some(callee)) = (name(function_id), name(callee_function_id))
        {
            splices
                .entry((caller, *code_object_id))
                .or_default()
                .insert(callee);
        }
    }
    assert!(
        splices
            .iter()
            .any(|(&(caller, _), bodies)| caller == "build"
                && ["Pair", "Sum", "Swap", "Late"]
                    .iter()
                    .all(|name| bodies.contains(name))),
        "one build generation must splice all four constructors: {splices:?}"
    );
    assert!(
        splices
            .iter()
            .any(|(&(caller, _), bodies)| caller == "failing" && bodies.contains("Fail")),
        "failing must splice Fail: {splices:?}"
    );
    assert!(report.events().iter().any(|event| matches!(event,
        JitDebugEvent::InlineDeoptFrame { function_id, index: 1, total: 2, .. } if name(function_id) == Some("Fail")
    )), "the throw path must reconstruct Fail");
    completion
}

#[test]
fn inlined_constructors_match_the_interpreter() {
    let oracle = run(JitSelection::InterpreterOnly);
    let compiled = run(JitSelection::ProductionTiered);
    assert_eq!(compiled, oracle);
}
