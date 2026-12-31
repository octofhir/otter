//! Production template-tier iterator lifecycle coverage.
//!
//! # Contents
//! - Replaced next stays observable when compiling after a negative proof.
//! - Array and user iterator `next` completion from loop OSR.
//! - Abrupt `break` close and closer-registry start/end transitions.
//! - Getter/callback reentry without replaying a committed iterator opcode.
//! - A throwing next method exhausts its record without calling return.
//!
//! # Invariants
//! - `GetIterator` (built-in and user `[Symbol.iterator]()`) completes in
//!   machine code through the shared reentrant transition; the compiled body
//!   no longer side-exits at iterator acquisition.
//! - The observable close counter matches the interpreter oracle exactly.
//!
//! # See also
//! - `otter_vm::RuntimeCall::iterator_op`

use otter_runtime::{JitSelection, Runtime, SourceInput};

const SOURCE: &str = r#"
function arraySum(rounds) {
  let total = 0;
  for (let round = 0; round < rounds; round++) {
    for (const value of [1, 2, 3, 4]) total += value;
  }
  return total;
}

function closeOnBreak(rounds) {
  let nextCalls = 0;
  let closeCalls = 0;
  const iterable = {
    [Symbol.iterator]() {
      let value = 0;
      return {
        next() {
          nextCalls++;
          return { value: value++, done: false };
        },
        return() {
          closeCalls++;
          return { done: true };
        }
      };
    }
  };
  let total = 0;
  for (let round = 0; round < rounds; round++) {
    for (const value of iterable) {
      total += value;
      break;
    }
  }
  return [total, nextCalls, closeCalls].join(":");
}

function throwFromNext(rounds) {
  let calls = 0, caught = 0, closed = 0;
  const iterable = {
    [Symbol.iterator]() {
      return {
        next() {
          calls++;
          throw { count: calls };
        },
        return() {
          closed++;
          return {};
        }
      };
    }
  };
  for (let i = 0; i < rounds; i++) {
    try {
      for (const value of iterable) throw "unexpected value";
    } catch (error) {
      if (error.count === i + 1) caught++;
    }
  }
  return [calls, caught, closed].join(":");
}

JSON.stringify([arraySum(180), closeOnBreak(180), throwFromNext(180)]);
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
            "jit-iterator-lifecycle.js",
        )
        .expect("iterator matrix")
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
fn iterator_lifecycle_completes_from_loop_osr() {
    let (oracle, _, _) = run(JitSelection::InterpreterOnly);
    let (compiled, osr_attempts, reentrant) = run(JitSelection::Template);
    assert_eq!(oracle, r#"[1800,"0:180:180","180:180:0"]"#);
    assert_eq!(compiled, oracle);
    assert!(osr_attempts > 0, "fixture must enter at a loop OSR header");
    assert!(
        reentrant > 0,
        "iterator stepping and close must use the shared reentrant transition"
    );
}

#[test]
fn a_live_prototype_chain_with_overridden_next_cannot_authorize_dense_iteration() {
    let script = r#"
        const proto = Object.getPrototypeOf([][Symbol.iterator]());
        const saved = proto.next;
        let calls = 0;
        proto.next = function () { calls++; return {done: true}; };
        function consume(a) {
            let sum = 0;
            for (const item of a) sum += item;
            return sum;
        }
        const a = [1, 2, 3];
        let total = 0;
        for (let i = 0; i < 256; ++i) total += consume(a);
        proto.next = saved;
        JSON.stringify([calls, total, consume(a)]);
    "#;
    for selection in [JitSelection::InterpreterOnly, JitSelection::Template] {
        let mut runtime = Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(selection)
            .build()
            .unwrap();
        let result = runtime
            .run_script(SourceInput::from_javascript(script), "overridden-next.js")
            .unwrap();
        assert_eq!(result.completion_string(), "[256,0,6]");
    }
}
