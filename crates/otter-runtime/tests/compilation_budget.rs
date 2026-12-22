//! Admission of concurrent UTF-8 compiler inputs.
//!
//! # Contents
//! Script, file, cache, eval and deferred function compilation.
//!
//! # Invariants
//! Failure releases all input bytes and leaves the runtime reusable.

use otter_runtime::embedding::{
    OtterError, ResourceAccount, ResourceClass, ResourceError, ResourceLimits, Runtime, SourceInput,
};

const CLASS: ResourceClass = ResourceClass::CompilationBytes;
const LIMIT: u64 = 16 << 20;

fn setup() -> (Runtime, ResourceAccount) {
    let account = ResourceAccount::new(ResourceLimits::builder().limit(CLASS, LIMIT).build());
    let runtime = Runtime::builder()
        .resource_account(account.clone())
        .build()
        .unwrap();
    (runtime, account)
}

fn rejected<T>(outcome: Result<T, OtterError>) -> u64 {
    match outcome {
        Err(OtterError::Resource {
            error:
                ResourceError::Exhausted {
                    class: CLASS,
                    requested,
                    ..
                },
        }) => requested,
        Err(e) => panic!("unexpected error {e:?}"),
        Ok(_) => panic!("compiler bypassed budget"),
    }
}

#[test]
fn utf8_limit_is_exact_and_syntax_errors_return_the_lease() {
    let (mut rt, account) = setup();
    let text = "'выдра'";
    let bytes = text.len() as u64;
    let other = account.reserve_exact(CLASS, LIMIT - bytes).unwrap();
    let one = account.reserve_exact(CLASS, 1).unwrap();
    assert_eq!(
        rejected(rt.run_script(SourceInput::from_javascript(text), "a.js")),
        bytes
    );
    drop(one);
    assert!(
        rt.run_script(SourceInput::from_javascript("var ="), "bad.js")
            .is_err()
    );
    rt.run_script(SourceInput::from_javascript(text), "a.js")
        .unwrap();
    assert_eq!(account.snapshot().get(CLASS).current(), LIMIT - bytes);
    drop(other);
    assert_eq!(account.snapshot().get(CLASS).current(), 0);
}

#[test]
fn verified_cache_hit_skips_compiler_but_invalid_bytes_require_admission() {
    let (mut rt, account) = setup();
    let source = || SourceInput::from_javascript("21+21");
    let (_, bytes) = rt.run_script_cached(source(), "a.js", None).unwrap();
    let bytes = bytes.unwrap();
    let _other = account.reserve_exact(CLASS, LIMIT).unwrap();
    assert_eq!(
        rejected(rt.run_script_cached(source(), "a.js", Some(&[]))),
        5
    );
    let (_, fresh) = rt
        .run_script_cached(source(), "a.js", Some(&bytes))
        .unwrap();
    assert!(fresh.is_none());
}

#[test]
fn eval_cannot_catch_a_quota_failure_and_outer_input_is_released_before_execution() {
    let (mut rt, account) = setup();
    let text = "try { eval(' '.repeat(5000)+'42') } catch(e) { 0 }";
    let other = account.reserve_exact(CLASS, LIMIT - 5001).unwrap();
    assert_eq!(
        rejected(rt.run_script(SourceInput::from_javascript(text), "outer.js")),
        5002
    );
    drop(other);
    let _exact = account.reserve_exact(CLASS, LIMIT - 5002).unwrap();
    rt.run_script(SourceInput::from_javascript(text), "outer.js")
        .unwrap();
}

#[test]
fn files_reject_before_parse_and_retry() {
    let (mut rt, account) = setup();
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in [
        ("entry.mjs", "export const answer=42;"),
        ("entry.ts", "const answer:number=42;"),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        let other = account.reserve_exact(CLASS, LIMIT).unwrap();
        assert_eq!(rejected(rt.check_file(&path)), text.len() as u64);
        drop(other);
        rt.check_file(&path).unwrap();
        assert_eq!(account.snapshot().get(CLASS).current(), 0);
    }
}

#[test]
fn deferred_body_needs_admission_only_until_compiled() {
    let (mut rt, account) = setup();
    let text = "function answer(){return 42;}";
    rt.run_script(SourceInput::from_javascript(text), "lazy.js")
        .unwrap();
    let f = rt.global_function("answer").unwrap();
    let other = account.reserve_exact(CLASS, LIMIT).unwrap();
    assert_eq!(rejected(rt.call(f, &[])), text.len() as u64);
    drop(other);
    rt.call(f, &[]).unwrap();
    let _other = account.reserve_exact(CLASS, LIMIT).unwrap();
    rt.call(f, &[]).unwrap();
}

#[test]
fn dynamic_dependency_exhaustion_reaches_the_host_without_a_failure_stub() {
    let (mut rt, account) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("entry.mjs");
    std::fs::write(&path, "import('./large.mjs').catch(() => {});").unwrap();
    let dependency = format!("{}export default 42;", " ".repeat(4096));
    std::fs::write(dir.path().join("large.mjs"), &dependency).unwrap();
    let other = account.reserve_exact(CLASS, LIMIT - 2048).unwrap();
    assert_eq!(rejected(rt.check_file(&path)), dependency.len() as u64);
    drop(other);
    rt.check_file(&path).unwrap();
    assert_eq!(account.snapshot().get(CLASS).current(), 0);
}

#[test]
fn hook_and_background_preparation_share_the_same_limit() {
    use otter_runtime::{PreparedScript, RuntimeCompileRequest};
    let (mut consumer, account) = setup();
    let shared = account.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut producer = Runtime::builder()
        .resource_account(account.clone())
        .compile_hook(move |request: RuntimeCompileRequest<'_>| {
            let source = request.source;
            if source.url == "hook.js" {
                let worker = shared.clone();
                let prepared = std::thread::spawn(move || {
                    PreparedScript::prepare_with_account(
                        SourceInput::from_javascript("42"),
                        "other.js",
                        None,
                        &worker,
                    )
                })
                .join()
                .unwrap();
                tx.send(prepared).unwrap();
            }
            Ok(otter_compiler::compile_script_source_to_module(
                &source.text,
                source.kind,
                &source.url,
            )
            .unwrap())
        })
        .build()
        .unwrap();
    let other = account.reserve_exact(CLASS, LIMIT - 3).unwrap();
    producer
        .run_script(SourceInput::from_javascript("1+1"), "hook.js")
        .unwrap();
    drop(other);
    assert_eq!(
        rejected(consumer.run_prepared_script(rx.try_recv().unwrap())),
        2
    );
    assert_eq!(account.snapshot().get(CLASS).current(), 0);
}
