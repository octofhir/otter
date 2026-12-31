//! Guarded code point construction across native entry and deoptimization.
//!
//! # Contents
//! - Installed code handles Latin-1 directly and resumes wider values.
//! - Conversion and callable replacements run once even after folding length.
//!
//! # Invariants
//! - No wrapping or truncation can precede validation.
//! - Each probe enters the optimized generation whose IR is inspected.
//!
//! # See also
//! - [super::compare_with_entry_probes] compares with the interpreter.

use super::*;

const SETUP: &str = r#"
function make(x) {
    for (let i = 0; i < 4; ++i) {}
    return String.fromCodePoint(x);
}
for (let i = 0; i < 3000; ++i) {
    if (make(i & 255).charCodeAt(0) !== (i & 255)) throw 1;
}
"#;

#[test]
fn shared_code_point_guards_the_full_input_before_reading_a_unit() {
    for (source, result) in [
        ("String(make(0x10041).codePointAt(0));", "65601"),
        ("String(make(0xd800).charCodeAt(0));", "55296"),
        (
            r#"
let seen = "";
for (const x of [1.5, -1, 0x110000, NaN, Infinity]) {
    try { make(x); } catch (e) { if (e instanceof RangeError) seen += "x"; }
}
seen;
"#,
            "xxxxx",
        ),
        (
            r#"
let conversions = 0;
const marker = {};
let caught = false;
try { make({ valueOf() { ++conversions; throw marker; } }); }
catch (e) { caught = e === marker; }
[caught, conversions].join(',');
"#,
            "true,1",
        ),
        (
            r#"
let gets = 0, calls = 0;
const saved = String.fromCodePoint;
Object.defineProperty(String, "fromCodePoint", {get() {
    ++gets; return function(x) { ++calls; return x + 7; };
}});
[make(65), gets, calls, saved(65)].join(',');
"#,
            "72,1,1,A",
        ),
    ] {
        let run = compare_with_entry_probes(
            SETUP,
            source,
            result,
            &[
                entry_probe("make", "make(65);", "A"),
                entry_probe("make", "String(make(-0).charCodeAt(0));", "0"),
                entry_probe("make", "String(make(255).charCodeAt(0));", "255"),
            ],
            &[],
        );
        let ir = &run.optimized_ir[&run.entry_probes[0]];
        assert!(
            ir.contains("StringFromCharCode")
                && ir.contains("CheckBounds")
                && !ir.contains("CallJs"),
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
fn replacing_the_foreign_constructor_property_leaves_the_local_one_intact() {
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
        .run_script_in_realm(realm, SourceInput::from_javascript(SETUP), "foreign.js")
        .unwrap();
    let other = runtime
        .run_script_in_realm(
            realm,
            SourceInput::from_javascript("String.fromCodePoint = () => 'foreign'; make(65);"),
            "replace.js",
        )
        .unwrap();
    assert_eq!(other.completion_string(), "foreign");
    let local = runtime
        .run_script(SourceInput::from_javascript("make(65);"), "local-again.js")
        .unwrap();
    assert_eq!(local.completion_string(), "A");
}
