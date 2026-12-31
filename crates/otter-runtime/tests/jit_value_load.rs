//! Production template-tier static value-load coverage.
//!
//! # Contents
//! - `Math.*`, `Symbol.*`, BigInt literal, and string-index loads from loop OSR.
//!
//! # Invariants
//! - Ordinary property reads preserve receiver semantics. A `with` lookup
//!   uses the intrinsic unscopables symbol even under a shadowing binding.
//! - Loop results must match the interpreter oracle.
//!
//! # See also
//! - `otter_vm::RuntimeCall::scalar_values`

use otter_runtime::{JitSelection, Runtime, SourceInput};

const SOURCE: &str = r#"
function loads(rounds) {
  let acc = 0;
  const text = "otter";
  for (let round = 0; round < rounds; round++) {
    acc += Math.PI > 3 ? 1 : 0;
    if (Symbol.iterator) acc++;
    acc += Number(10n % 3n);
    acc += text[round % 5].charCodeAt(0) & 1;
  }
  return acc;
}

function readWith(rounds) {
  let total = 0;
  let x = 7;
  const hidden = {x: true};
  const object = {x: 11, [Symbol.unscopables]: hidden};
  const original = globalThis.Symbol;
  globalThis.Symbol = {unscopables: "wrong", iterator: "wrong"};
  for (let i = 0; i < rounds; i++) {
    hidden.x = (i & 1) === 0;
    const Symbol = null;
    with (object) { total += x; }
  }
  function* delegate() { yield* [3]; }
  if (delegate().next().value !== 3 || Symbol.iterator !== "wrong")
    throw new Error("iterator or global Symbol lookup");
  globalThis.Symbol = original;
  return total;
}
if (readWith(180) !== 1620) throw new Error("unscopables");
if ("abc"[5] !== undefined || "😀".length !== 2 || [,,].length !== 2)
  throw new Error("length or index semantics");
loads(180);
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
            "jit-value-load.js",
        )
        .expect("value-load matrix")
        .completion_string()
        .to_owned();
    let stats = runtime.execution_stats();
    (completion, stats.jit_osr_attempts)
}

#[test]
fn value_loads_match_oracle() {
    let (oracle, _) = run(JitSelection::InterpreterOnly);
    let (compiled, osr_attempts) = run(JitSelection::Template);
    assert_eq!(compiled, oracle);
    assert!(osr_attempts > 0, "fixture must enter at a loop OSR header");
}
