//! Admission of concurrent UTF-8 compiler inputs.
//!
//! # Contents
//! Script, file, cache, eval, deferred function linking and async restore.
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
        .jit_selection(otter_runtime::JitSelection::InterpreterOnly)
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
        .jit_selection(otter_runtime::JitSelection::InterpreterOnly)
        .resource_account(account.clone())
        .compile_hook(move |source: RuntimeCompileRequest<'_>| {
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
                source.text,
                source.kind,
                source.url,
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

// Admit exactly the rejected allocation on the next attempt. A different
// error, wrong resource class or inconsistent ledger is a test failure.
fn missing_bytes(error: OtterError, expected: ResourceClass) -> u64 {
    let OtterError::Resource {
        error:
            ResourceError::Exhausted {
                class,
                requested,
                in_use,
                limit,
            },
    } = error
    else {
        panic!("expected {expected} exhaustion, got {error:?}")
    };
    assert_eq!(class, expected);
    assert_eq!(limit, LIMIT);
    assert!(requested > limit - in_use);
    requested - (limit - in_use)
}

#[test]
fn deferred_link_preserves_source_quota_and_retries_without_executing_twice() {
    let class = ResourceClass::SourceModuleBytes;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, LIMIT).build());
    let mut rt = Runtime::builder()
        .resource_account(account.clone())
        .build()
        .unwrap();
    rt.run_script(
        SourceInput::from_javascript("globalThis.calls=0;function answer(){calls++;return 42}"),
        "lazy.js",
    )
    .unwrap();
    let f = rt.global_function("answer").unwrap();
    let baseline = account.snapshot().get(class).current();
    let mut available = 0;
    let mut failures = 0;
    loop {
        let lease = account
            .reserve_exact(class, LIMIT - baseline - available)
            .unwrap();
        let result = rt.call(f, &[]);
        drop(lease);
        assert_eq!(account.snapshot().get(CLASS).current(), 0);
        let Err(error) = result else { break };
        available += missing_bytes(error, class);
        failures += 1;
    }
    assert!(failures >= 2);
    assert_eq!(
        rt.context().global_object().unwrap().get("calls").unwrap(),
        Some(otter_runtime::embedding::RuntimeGlobalValue::Number(1.))
    );
}

#[test]
fn async_restore_returns_all_leases_on_failure_and_retries_the_same_bytes() {
    use ResourceClass::{CompilationBytes, SnapshotRestoreBytes, SourceModuleBytes};
    let source = "function make(x){return async function work(){const y=await 2;answer=x+y}} globalThis.work=make(40);";
    let names = &["answer", "out"];
    let mut donor = Runtime::new();
    donor
        .run_script_deferred(
            SourceInput::from_javascript(format!(
                "{source} globalThis.answer=0;globalThis.out=work()"
            )),
            "donor.js",
        )
        .unwrap();
    let bytes = donor
        .context()
        .global_object()
        .unwrap()
        .snapshot_with_async_frames(names, &[], &["work"])
        .unwrap();
    drop(donor);
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(SnapshotRestoreBytes, LIMIT)
            .limit(CompilationBytes, LIMIT)
            .limit(SourceModuleBytes, LIMIT)
            .build(),
    );
    let template = Runtime::builder()
        .resource_account(account.clone())
        .build_template(SourceInput::from_javascript(source), "receiver.js")
        .unwrap();
    let restore = || template.build_from_async_checkpoint(names, &[], &[], &["work"], &bytes);
    let baseline = account.snapshot();
    // Leave room for the template itself so exhaustion reaches lazy linking.
    let empty = template.build().unwrap();
    let image_source = account.snapshot().get(SourceModuleBytes).current()
        - baseline.get(SourceModuleBytes).current();
    drop(empty);
    let check_released = || {
        let after = account.snapshot();
        for class in ResourceClass::ALL {
            assert_eq!(
                after.get(class).current(),
                baseline.get(class).current(),
                "{class}"
            );
        }
    };
    // Start one byte short, then admit exactly the failed request. This
    // walks each new high-water mark, including first-use CodeBlocks.
    for (class, mut available) in [
        (SnapshotRestoreBytes, bytes.len() as u64 - 1),
        (CompilationBytes, source.len() as u64 - 1),
        (SourceModuleBytes, image_source),
    ] {
        let mut refusals = 0;
        let mut target = loop {
            let lease = account
                .reserve_exact(class, LIMIT - baseline.get(class).current() - available)
                .unwrap();
            if class == SourceModuleBytes && refusals == 0 {
                drop(template.build().unwrap());
            }
            let result = restore();
            drop(lease);
            match result {
                Ok(runtime) => break runtime,
                Err(error) => {
                    available += missing_bytes(error, class);
                    refusals += 1;
                    check_released();
                }
            }
        };
        match class {
            SnapshotRestoreBytes => {
                assert_eq!(available, bytes.len() as u64 + template.heap_image_bytes())
            }
            CompilationBytes => assert_eq!(available, source.len() as u64),
            SourceModuleBytes => assert!(refusals >= 2),
            _ => unreachable!(),
        }
        target.force_gc().unwrap();
        target.run_microtasks().unwrap();
        assert_eq!(
            target
                .context()
                .global_object()
                .unwrap()
                .get("answer")
                .unwrap(),
            Some(otter_runtime::embedding::RuntimeGlobalValue::Number(42.))
        );
        drop(target);
        check_released();
    }
}
