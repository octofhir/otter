//! Production template-tier intrinsic-call coverage.
//!
//! # Contents
//! - `ArrayBuffer`, `SharedArrayBuffer`, `DataView`, `BigInt` and Promise calls
//!   from loop OSR.
//!
//! # Invariants
//! - The compiler resolves actual callable values before their arguments.
//! - Native calls preserve ordinary completion and source/root ownership after
//!   loop OSR; every result matches the interpreter oracle.
//!
//! # See also
//! - `otter_vm::JitNativeCall` owns the source call's selected native entry.

use otter_runtime::{JitSelection, Runtime, SourceInput};

const SOURCE: &str = r#"
let executions = 0;
const pending = new Promise(resolve => { executions++; resolve(7); });
const attempted = Promise.try(() => { executions++; return pending; });
if (executions !== 2 || !(attempted instanceof Promise)) throw new Error("Promise calls");

function intrinsics(rounds) {
  let acc = 0;
  for (let round = 0; round < rounds; round++) {
    const ab = new ArrayBuffer(8);
    acc += ab.byteLength;
    const b = BigInt(round);
    acc += Number(BigInt.asUintN(8, b));
    const dv = new DataView(ab);
    acc += dv.byteLength;
    acc += ArrayBuffer.isView(dv) ? 1 : 0;
    const shared = new SharedArrayBuffer(8);
    acc += shared.byteLength;
    const p = Promise.resolve(round);
    acc += p ? 1 : 0;
  }
  return acc;
}

intrinsics(180);
"#;

fn run(selection: JitSelection) -> (String, u64) {
    let mut runtime = Runtime::builder()
        .jit_compile_threads(0)
        .jit_selection(selection)
        .build()
        .expect("runtime");
    let completion = runtime
        .run_script(
            SourceInput::from_javascript(SOURCE.to_string()),
            "jit-intrinsic-calls.js",
        )
        .expect("intrinsic matrix")
        .completion_string()
        .to_owned();
    let stats = runtime.execution_stats();
    (completion, stats.jit_osr_attempts)
}

#[test]
fn intrinsic_calls_match_oracle() {
    let (oracle, _) = run(JitSelection::InterpreterOnly);
    let (compiled, osr_attempts) = run(JitSelection::Template);
    assert_eq!(oracle, "20790");
    assert_eq!(compiled, oracle);
    assert!(osr_attempts > 0, "fixture must enter at a loop OSR header");
}
