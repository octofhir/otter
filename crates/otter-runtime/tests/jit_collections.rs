//! Production template-tier collection-allocation coverage.
//!
//! # Contents
//! - `new Map`/`new Set`, `new WeakRef`, and
//!   `new FinalizationRegistry` from loop OSR.
//!
//! # Invariants
//! - Ordinary constructor calls preserve seeded entries and weak targets
//!   across tier transitions and moving collection.
//!
//! # See also
//! - `collection_allocation_matches_oracle`

use otter_runtime::{JitSelection, Runtime, SourceInput};

const SOURCE: &str = r#"
function collections(rounds) {
  let acc = 0;
  for (let round = 0; round < rounds; round++) {
    const m = new Map([["k", round]]);
    acc += m.get("k");
    const s = new Set([round, round + 1]);
    acc += s.size;
    const w = new WeakRef({ v: round });
    acc += w.deref().v;
    const fr = new FinalizationRegistry(() => {});
    acc += fr ? 1 : 0;
  }
  return acc;
}

collections(180);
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
            "jit-collections.js",
        )
        .expect("collections matrix")
        .completion_string()
        .to_owned();
    let stats = runtime.execution_stats();
    (completion, stats.jit_osr_attempts)
}

#[test]
fn collection_allocation_matches_oracle() {
    let (oracle, _) = run(JitSelection::InterpreterOnly);
    let (compiled, osr_attempts) = run(JitSelection::Template);
    assert_eq!(oracle, "32760");
    assert_eq!(compiled, oracle);
    assert!(osr_attempts > 0, "fixture must enter at a loop OSR header");
}
