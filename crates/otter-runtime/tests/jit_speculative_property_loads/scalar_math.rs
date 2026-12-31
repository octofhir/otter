//! Numeric reductions behind a loaded Math callable.
//!
//! # Contents
//! - Native entry and IR proofs for a nonconstant cube root.
//! - Replacement and coercion effects in the default and an additional realm.
//!
//! # Invariants
//! - A guard can leave only before conversion. No lookup, callback or throw
//!   can be repeated when the original call resumes.
//!
//! # See also
//! - [super::compare_with_entry_probes] verifies generation ownership.

use super::*;

const SETUP: &str = r#"
function root(x) {
    for (let i = 0; i < 4; ++i) {}
    return Math.cbrt(x);
}
for (let i = 0; i < 3000; ++i) {
    if (Math.round(root(i & 1 ? -8.0 : 27.0)) !== (i & 1 ? -2 : 3)) throw 1;
}
"#;

const REPLACE: &str = r#"
const original = Math.cbrt;
let gets = 0, calls = 0;
Object.defineProperty(Math, 'cbrt', {get() {
    ++gets; return function(x) { ++calls; return x + 1; };
}});
[root(4), gets, calls, Math.round(original(8))].join(',');
"#;

#[test]
fn numeric_inputs_enter_the_cube_root_reduction_and_misses_run_once() {
    for (source, result) in [
        (REPLACE, "5,1,1,2"),
        (
            r#"
let conversions = 0;
const marker = {};
let caught = false;
try { root({ valueOf() { ++conversions; throw marker; } }); }
catch (e) { caught = e === marker; }
[caught, conversions].join(',');
"#,
            "true,1",
        ),
    ] {
        let run = compare_with_entry_probes(
            SETUP,
            source,
            result,
            &[
                entry_probe("root", "String(Math.round(root(-8)));", "-2"),
                entry_probe("root", "String(Object.is(root(-0), -0));", "true"),
                entry_probe("root", "String(Number.isNaN(root(NaN)));", "true"),
            ],
            &[],
        );
        let ir = &run.optimized_ir[&run.entry_probes[0]];
        assert!(
            ir.contains("Float64Math(Cbrt)") && !ir.contains("CallJs"),
            "{ir}"
        );
        assert!(
            run.entry_probes
                .iter()
                .all(|probe| probe == &run.entry_probes[0])
        );
    }
}

#[test]
fn changing_another_realms_math_does_not_replace_the_local_callable() {
    let mut runtime = Runtime::builder()
        .jit_compile_threads(0)
        .jit_selection(JitSelection::ProductionTiered)
        .build()
        .unwrap();
    let realm = runtime.create_realm().unwrap();
    runtime
        .run_script(SourceInput::from_javascript(SETUP), "local.js")
        .unwrap();
    runtime
        .run_script_in_realm(realm, SourceInput::from_javascript(SETUP), "other.js")
        .unwrap();
    let other = runtime
        .run_script_in_realm(realm, SourceInput::from_javascript(REPLACE), "replace.js")
        .unwrap();
    assert_eq!(other.completion_string(), "5,1,1,2");
    let local = runtime
        .run_script(
            SourceInput::from_javascript("String(Math.round(root(8)))"),
            "unchanged.js",
        )
        .unwrap();
    assert_eq!(local.completion_string(), "2");
}
