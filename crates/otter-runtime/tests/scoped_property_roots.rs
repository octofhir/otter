//! Moving roots for reentrant JSON callbacks and property copying.
//!
//! # Contents
//! - Reused sibling slots, interrupted recursion and symbol-keyed assignment.
//!
//! # Invariants
//! - Reentry preserves every ancestor and the current callback receiver.
//! - A failed walk releases its handles before another walk starts.

#![forbid(unsafe_code)]

use otter_runtime::{Runtime, SourceInput};

#[test]
fn scoped_properties_survive_reentry_and_abrupt_completion() {
    let mut runtime = Runtime::builder().build().unwrap();
    let script = r#"
        const sibling = { n: 7 };
        const cycle = {};
        cycle.self = cycle;
        let failed = 0;
        try { JSON.stringify(cycle); } catch (error) { failed += error instanceof TypeError; }
        try { JSON.stringify([sibling], () => { throw 1 }); } catch (error) { failed += error; }
        const holder = { get items() { return [sibling, sibling]; } };
        const text = JSON.stringify(holder, function (key, value) {
            if (key === "n") {
                if (this !== sibling) throw "receiver";
                return JSON.parse(JSON.stringify({v: value})).v + 1;
            }
            return value;
        });
        const revived = JSON.parse(text, function (key, value, ctx) {
            if (key === "n") return ctx.source + JSON.stringify([value]);
            return value;
        });
        const sym = Symbol("late");
        const source = { get early() { return JSON.stringify(revived); }, [sym]: sibling };
        const copy = Object.assign({}, source);
        [failed, text, copy.early, copy[sym] === sibling].join("|")
    "#;
    let result = runtime
        .run_script(SourceInput::from_javascript(script), "file:///scoped.js")
        .unwrap();
    assert_eq!(
        result.completion_string(),
        r#"2|{"items":[{"n":8},{"n":8}]}|{"items":[{"n":"8[8]"},{"n":"8[8]"}]}|true"#
    );
}
