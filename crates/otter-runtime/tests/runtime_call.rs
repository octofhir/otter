//! An embedder calls a kept JavaScript function as one turn, without
//! compiling source.
//!
//! # Invariants
//!
//! - A call returns the function's completion and takes the microtask
//!   checkpoint afterwards, as a `run_script` of the same call would.
//! - A call links no code.
//! - An exception nothing catches is the call's error; the checkpoint still
//!   runs.
//! - An interrupt stops a call.

use otter_runtime::{CallArgument, Runtime, SourceInput};

fn runtime_with(source: &str) -> Runtime {
    let mut runtime = Runtime::builder().build().expect("runtime");
    runtime
        .run_script(SourceInput::from_javascript(source), "file:///call.js")
        .expect("setup runs");
    runtime
}

#[test]
fn a_call_returns_the_completion_and_drains_microtasks() {
    let mut runtime = runtime_with(
        r#"
var log = [];
function dispatch(kind, n, flag, text, nothing, missing) {
  Promise.resolve().then(() => log.push('microtask ' + kind));
  log.push([kind, n, flag, text, nothing, missing].join(':'));
  return n * 2;
}
function read() { return log.join('|'); }
"#,
    );
    let dispatch = runtime.global_function("dispatch").expect("a function");
    let read = runtime.global_function("read").expect("a function");
    let result = runtime
        .call(
            dispatch,
            &[
                CallArgument::String("click"),
                CallArgument::Number(21.0),
                CallArgument::Bool(true),
                CallArgument::String("x"),
                CallArgument::Null,
                CallArgument::Undefined,
            ],
        )
        .expect("a call");
    assert_eq!(result.completion_string(), "42");
    let log = runtime.call(read, &[]).expect("a call");
    assert_eq!(log.completion_string(), "click:21:true:x::|microtask click");
    runtime.release_function(dispatch);
    runtime.release_function(read);
}

#[test]
fn a_call_links_no_code() {
    let mut runtime = runtime_with("var n = 0; function tick() { return ++n; }");
    let tick = runtime.global_function("tick").expect("a function");
    runtime.call(tick, &[]).expect("a call");
    let chunks = runtime.linked_code_chunks();
    for _ in 0..100 {
        runtime.call(tick, &[]).expect("a call");
    }
    assert_eq!(runtime.linked_code_chunks(), chunks);
    assert_eq!(
        runtime.call(tick, &[]).expect("a call").completion_string(),
        "102"
    );
    // The same turn through source links a chunk every time.
    runtime
        .run_script(SourceInput::from_javascript("tick()"), "<turn>")
        .expect("a turn");
    assert!(runtime.linked_code_chunks() > chunks);
}

#[test]
fn an_uncaught_exception_is_the_calls_error_after_the_checkpoint() {
    let mut runtime = runtime_with(
        r#"
var settled = false;
function fail() { Promise.resolve().then(() => { settled = true; }); throw new TypeError('nope'); }
function wasSettled() { return settled; }
"#,
    );
    let fail = runtime.global_function("fail").expect("a function");
    let error = runtime.call(fail, &[]).expect_err("a throw");
    assert!(error.to_string().contains("nope"), "{error}");
    let was_settled = runtime.global_function("wasSettled").expect("a function");
    assert_eq!(
        runtime
            .call(was_settled, &[])
            .expect("a call")
            .completion_string(),
        "true"
    );
}

#[test]
fn a_name_that_is_not_a_callable_global_is_refused() {
    let mut runtime = runtime_with("var notAFunction = 1;");
    assert!(runtime.global_function("notAFunction").is_err());
    assert!(runtime.global_function("missing").is_err());
}

#[test]
fn an_interrupt_stops_a_call() {
    let mut runtime = runtime_with("function spin() { for (;;) {} }");
    let spin = runtime.global_function("spin").expect("a function");
    let interrupt = runtime.interrupt_handle();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        interrupt.interrupt();
    });
    assert!(runtime.call(spin, &[]).is_err());
    stopper.join().expect("stopper");
}

#[test]
fn kept_functions_are_local_to_the_runtime_that_rooted_them() {
    let source = "var calls = 0; function tick() { return ++calls; }";
    let mut first = runtime_with(source);
    let mut second = runtime_with(source);
    let first_tick = first.global_function("tick").unwrap();
    let second_tick = second.global_function("tick").unwrap();

    assert!(matches!(
        second.call(first_tick, &[]),
        Err(otter_runtime::OtterError::Usage { .. })
    ));
    assert!(!second.release_function(first_tick));
    assert_eq!(
        second.call(second_tick, &[]).unwrap().completion_string(),
        "1"
    );
    assert_eq!(
        first.call(first_tick, &[]).unwrap().completion_string(),
        "1"
    );
    assert!(first.release_function(first_tick));
    assert!(first.call(first_tick, &[]).is_err());
}

#[test]
fn restored_runtime_rejects_a_donor_function_after_the_donor_drops() {
    let (snapshot, donor_function) = {
        let mut donor = Runtime::builder().build().unwrap();
        let snapshot = donor.capture_isolate_snapshot().unwrap();
        (snapshot, donor.global_function("parseInt").unwrap())
    };
    let mut restored = Runtime::from_isolate_snapshot(&snapshot).unwrap();
    let local = restored.global_function("parseInt").unwrap();
    assert!(!restored.release_function(donor_function));
    assert!(matches!(
        restored.call(donor_function, &[]),
        Err(otter_runtime::OtterError::Usage { .. })
    ));
    assert_eq!(
        restored
            .call(local, &[CallArgument::String("42")])
            .unwrap()
            .completion_string(),
        "42"
    );
}

#[test]
fn direct_template_calls_use_fresh_isolates_and_return_admission_on_all_exits() {
    use otter_runtime::embedding::{ResourceAccount, ResourceClass, ResourceLimits};
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(ResourceClass::Isolates, 1)
            .build(),
    );
    let template = Runtime::builder()
        .resource_account(account.clone())
        .build_template(
            SourceInput::from_javascript(
                r#"
        let counter = 0;
        function answer(x) { return ++counter + x; }
        function fail() { throw new Error("bad input"); }
        "#,
            ),
            "direct.js",
        )
        .unwrap();
    for _ in 0..2 {
        let value = template
            .call("answer", &[CallArgument::Number(41.0)])
            .unwrap();
        assert_eq!(value.completion_string(), "42");
        assert!(template.call("missing", &[]).is_err());
        assert!(
            template
                .call("fail", &[])
                .unwrap_err()
                .to_string()
                .contains("bad input")
        );
        assert_eq!(account.snapshot().get(ResourceClass::Isolates).current(), 0);
    }
}

#[test]
fn named_call_observes_replacement_and_keeps_string_data_rooted() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                r#"
        let settled = false;
        function handle() {
            "use strict";
            if (this !== undefined) throw Error("receiver");
            queueMicrotask(() => { settled = true; });
            globalThis.handle = () => settled;
            return Array.prototype.join.call(arguments, "|");
        }
        globalThis["a.b"] = handle;
        "#,
            ),
            "direct.js",
        )
        .unwrap();
    let mut runtime = template.build().unwrap();
    let old = runtime.global_function("handle").unwrap();
    let data = [
        "one",
        "two",
        "三",
        "'); throw 1; //",
        "5",
        "6",
        "7",
        "8",
        "9",
        "ten",
    ];
    let result = runtime
        .call_global("handle", &data.map(CallArgument::String))
        .unwrap();
    assert_eq!(result.completion_string(), data.join("|"));
    runtime.force_gc().unwrap();
    assert_eq!(
        runtime
            .call_global("handle", &[])
            .unwrap()
            .completion_string(),
        "true"
    );
    assert_eq!(runtime.call(old, &[]).unwrap().completion_string(), "");
    assert!(runtime.release_function(old));
    assert_eq!(
        runtime
            .call_global("a.b", &[CallArgument::String("ok")])
            .unwrap()
            .completion_string(),
        "ok"
    );
    assert!(runtime.call_global("handle()", &[]).is_err());
    assert_eq!(runtime.scripts_compiled(), 0);
}

#[test]
fn direct_calls_respect_the_template_work_budget() {
    use otter_runtime::embedding::{OtterError, WorkBudget, WorkBudgetExceededAction};
    let template = Runtime::builder().work_budget(WorkBudget {
        max_work_units_per_turn: Some(500),
        on_exceeded: WorkBudgetExceededAction::Reject,
        ..Default::default()
    }).build_template(SourceInput::from_javascript(
        "function expensive() { let n = 0; for (let i = 0; i < 50000; i++) n += i; return n; }"
    ), "direct.js").unwrap();
    let err = template.call("expensive", &[]).unwrap_err();
    assert!(
        matches!(&err, OtterError::Runtime { diagnostic } if diagnostic.code == "BUDGET_EXCEEDED"),
        "{err:?}"
    );
}
