//! Production template-tier `Function.prototype.bind` coverage.
//!
//! # Contents
//! - Plain bound-argument capture and invocation from loop OSR.
//! - Accessor `name` getter reentry during bind without replaying the opcode.
//! - Prototype and metadata traps on method and extracted calls.
//! - Receiver and argument forwarding across array-like getters.
//!
//! # Invariants
//! - The observable getter-call counter and every bound result match the
//!   interpreter oracle exactly.
//!
//! # See also
//! - `otter_vm::Interpreter` handles ordinary method calls.

use otter_runtime::{JitSelection, Runtime, SourceInput};

const SOURCE: &str = r#"
function plainBind(rounds) {
  function target(a, b) { return this.base + a + b; }
  const ctx = { base: 10 };
  let sum = 0;
  for (let round = 0; round < rounds; round++) {
    const bound = target.bind(ctx, round);
    sum += bound(1);
  }
  return sum;
}

function accessorName(rounds) {
  let nameReads = 0;
  const target = function (a) { return a * 2; };
  Object.defineProperty(target, "name", {
    get() { nameReads++; return "dyn"; },
    configurable: true,
  });
  let out = 0;
  for (let round = 0; round < rounds; round++) {
    const bound = target.bind(null, round);
    out += bound();
  }
  const boundName = target.bind(null).name;
  return [out, nameReads, boundName].join(":");
}

JSON.stringify([plainBind(180), accessorName(180)]);
"#;

fn run(selection: JitSelection) -> (String, u64, u64) {
    let mut runtime = Runtime::builder()
        .jit_compile_threads(0)
        .jit_selection(selection)
        .build()
        .expect("runtime");
    let completion = runtime
        .run_script(
            SourceInput::from_javascript(SOURCE.to_string()),
            "jit-bind-function.js",
        )
        .expect("bind matrix")
        .completion_string()
        .to_owned();
    let stats = runtime.execution_stats();
    (
        completion,
        stats.jit_osr_attempts,
        stats.jit_reentrant_stub_transitions,
    )
}

#[test]
fn bind_function_completes_from_loop_osr() {
    let (oracle, _, _) = run(JitSelection::InterpreterOnly);
    let (compiled, osr_attempts, reentrant) = run(JitSelection::Template);
    assert_eq!(oracle, r#"[18090,"32220:181:bound dyn"]"#);
    assert_eq!(compiled, oracle);
    assert!(osr_attempts > 0, "fixture must enter at a loop OSR header");
    assert!(
        reentrant > 0,
        "bind completion must use the shared reentrant transition"
    );
}

#[test]
fn method_and_extracted_bind_observe_the_same_traps_and_forward_operands() {
    const CASE: &str = r#"
    function exercise(extracted) {
      let log = "";
      const receiver = { base: 10 };
      const first = { value: 20 };
      function add(a, b) { return this.base + a.value + b.value; }
      const target = new Proxy(add, {
        getPrototypeOf(t) { log += "P"; return Object.getPrototypeOf(t); },
        getOwnPropertyDescriptor(t, key) {
          if (key === "length") log += "D";
          return Object.getOwnPropertyDescriptor(t, key);
        },
        get(t, key) {
          if (key === "length") log += "L";
          if (key === "name") log += "N";
          return t[key];
        }
      });
      const bound = extracted
        ? Function.prototype.bind.call(target, receiver, first)
        : target.bind(receiver, first);
      const list = {
        get length() { log += "A"; return 1; },
        get 0() { log += "B"; return { value: 12 }; }
      };
      const answer = bound.apply(null, list);
      return [log, bound.name, bound.length, answer].join("/");
    }
    exercise(false) + "|" + exercise(true);
    "#;
    for tier in [JitSelection::InterpreterOnly, JitSelection::Template] {
        let mut runtime = Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(tier)
            .build()
            .unwrap();
        let outcome = runtime
            .run_script(
                SourceInput::from_javascript(CASE.to_string()),
                "bind-traps.js",
            )
            .unwrap();
        assert_eq!(
            outcome.completion_string(),
            "PDLNAB/bound add/1/42|PDLNAB/bound add/1/42"
        );
    }
}
