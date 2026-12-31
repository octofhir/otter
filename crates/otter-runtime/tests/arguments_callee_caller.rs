//! Runtime coverage for legacy `arguments.callee.caller`.
//!
//! # Contents
//! - Caller identity, stack visibility and invocation through the recovered function.
//!
//! # Invariants
//! - An active sloppy ordinary caller is the function object itself.
//! - A strict caller is hidden and a completed callee has no live caller.
//!
//! # See also
//! - `otter_vm::function_ops` for the logical activation walk.

use otter_runtime::{Runtime, SourceInput};

fn run(source: &str) -> String {
    let mut rt = Runtime::builder().build().expect("runtime");
    rt.run_script(
        SourceInput::from_javascript(source),
        "<arguments-callee-caller>",
    )
    .expect("script")
    .completion_string()
    .to_string()
}

#[test]
fn arguments_callee_caller_tracks_only_visible_live_activations() {
    let completion = run(r#"
        function inner() {
            return arguments.callee.caller;
        }
        function outer() {
            return inner();
        }
        function strictOuter() {
            "use strict";
            // Keep this frame active by testing the result outside tail position.
            return inner() === null;
        }
        [outer() === outer, strictOuter(), inner.caller === null].join(",");
        "#);
    assert_eq!(completion, "true,true,true");
}

#[test]
fn arguments_callee_caller_invokes_the_original_function() {
    let completion = run(r#"
        function outer(flag) {
            if (flag === true) return "called";
            return inner();
        }
        function inner() {
            return arguments.callee.caller(true);
        }
        outer();
        "#);
    assert_eq!(completion, "called");
}
