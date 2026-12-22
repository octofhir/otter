//! Synchronous generator handoff across isolate boundaries.
//!
//! # Contents
//! Successive yields, identity, abrupt resumes and admission failures.
//!
//! # Invariants
//! Only checkpoint bytes travel. A receiver supplies the generator function and
//! neither restore nor a failed capture executes guest code.

use otter_runtime::embedding::{OtterError, Runtime, SourceInput};

const BODY: &str = "function* work(x){starts++;const a=yield x.n;const b=yield a+x.n;return b+x.n}";
const NAMES: &[&str] = &["it", "alias", "starts", "data"];
const FUNCTIONS: &[&str] = &["work"];

fn donor() -> Result<Runtime, OtterError> {
    let mut rt = Runtime::new();
    rt.run_script(SourceInput::from_javascript(format!(
        "{BODY} globalThis.starts=0;globalThis.data={{n:10}};globalThis.it=work(data);globalThis.alias=it;
         if(it.next().value!==10)throw 1"
    )),"donor.js")?;
    rt.force_gc()?;
    Ok(rt)
}

#[test]
fn moves_twice_preserving_arguments_aliases_and_resume_input() -> Result<(), OtterError> {
    let rt = donor()?;
    let first = rt
        .context()
        .global_object()?
        .snapshot_with_generators(NAMES, FUNCTIONS)?;
    let spent = rt.work_budget_stats().work_units_executed;
    drop(rt);
    let template =
        Runtime::builder().build_template(SourceInput::from_javascript(BODY), "worker.js")?;
    let mut next = template.build_from_generator_checkpoint(NAMES, FUNCTIONS, &first)?;
    assert_eq!(next.work_budget_stats().work_units_executed, spent);
    next.force_gc()?;
    assert_eq!(next.eval(SourceInput::from_javascript(
        "data.n=12;[it===alias, Object.getPrototypeOf(it)===work.prototype,alias.next(5).value,starts].join(',')"
    ))?.completion_string(),"true,true,17,1");
    let second = next
        .context()
        .global_object()?
        .snapshot_with_generators(NAMES, FUNCTIONS)?;
    drop(next);
    let mut last = template.build_from_generator_checkpoint(NAMES, FUNCTIONS, &second)?;
    last.force_gc()?;
    assert_eq!(
        last.eval(SourceInput::from_javascript(
            "let r=it.next(30);[r.value,r.done,alias.next().done,starts].join(',')"
        ))?
        .completion_string(),
        "42,true,true,1"
    );
    Ok(())
}

#[test]
fn catch_and_finally_survive_abrupt_resume() -> Result<(), OtterError> {
    const GUARDED: &str =
        "function* guarded(x){try {yield x;return 8} catch(e) {return x+e} finally {exits++}}";
    let names = &["it", "exits"];
    let mut donor = Runtime::new();
    donor.run_script(
        SourceInput::from_javascript(format!(
            "{GUARDED} globalThis.exits=0;globalThis.it=guarded(12);it.next()"
        )),
        "start.js",
    )?;
    let bytes = donor
        .context()
        .global_object()?
        .snapshot_with_generators(names, &["guarded"])?;
    drop(donor);
    let template =
        Runtime::builder().build_template(SourceInput::from_javascript(GUARDED), "end.js")?;
    for (operation, expected) in [
        ("throw(30)", "42,true,1"),
        ("return(9)", "9,true,1"),
        ("next()", "8,true,1"),
    ] {
        let mut worker = template.build_from_generator_checkpoint(names, &["guarded"], &bytes)?;
        worker.force_gc()?;
        assert_eq!(
            worker
                .eval(SourceInput::from_javascript(format!(
                    "const r=it.{operation};[r.value,r.done,exits].join(',')"
                )))?
                .completion_string(),
            expected
        );
    }
    Ok(())
}

#[test]
fn failed_capture_leaves_the_generator_resumable() -> Result<(), OtterError> {
    let mut rt = donor()?;
    let global = rt.context().global_object()?;
    assert!(global.snapshot(NAMES).is_err());
    assert!(
        global
            .snapshot_with_generators(NAMES, &["missing"])
            .is_err()
    );
    assert!(
        global
            .snapshot_with_generators(NAMES, &["work", "work"])
            .is_err()
    );
    let bytes = global.snapshot_with_generators(NAMES, FUNCTIONS)?;
    let template =
        Runtime::builder().build_template(SourceInput::from_javascript(BODY), "end.js")?;
    assert!(
        template
            .build_from_checkpoint(NAMES, &[], &[], &bytes)
            .is_err()
    );
    assert!(
        template
            .build_from_async_checkpoint(NAMES, &[], &[], FUNCTIONS, &bytes)
            .is_err()
    );
    for end in [0, bytes.len() / 2, bytes.len() - 1] {
        assert!(
            template
                .build_from_generator_checkpoint(NAMES, FUNCTIONS, &bytes[..end])
                .is_err()
        );
    }
    let mut corrupt = bytes.clone();
    let layout = corrupt
        .windows(BODY.len())
        .position(|s| s == BODY.as_bytes())
        .unwrap()
        + BODY.len();
    let ordinal =
        layout + 4 + u32::from_le_bytes(corrupt[layout..layout + 4].try_into().unwrap()) as usize;
    corrupt[ordinal..ordinal + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(
        template
            .build_from_generator_checkpoint(NAMES, FUNCTIONS, &corrupt)
            .is_err()
    );
    let changed = Runtime::builder().build_template(
        SourceInput::from_javascript(BODY.replace("b+x.n", "b-x.n")),
        "wrong.js",
    )?;
    assert!(
        changed
            .build_from_generator_checkpoint(NAMES, FUNCTIONS, &bytes)
            .is_err()
    );
    rt.eval(SourceInput::from_javascript("it.extra=1"))?;
    assert!(
        rt.context()
            .global_object()?
            .snapshot_with_generators(NAMES, FUNCTIONS)
            .is_err()
    );
    rt.force_gc()?;
    assert_eq!(
        rt.eval(SourceInput::from_javascript("it.next(5).value"))?
            .completion_string(),
        "15"
    );
    Ok(())
}

#[test]
fn refuses_unstarted_finished_delegated_and_async_iterators() -> Result<(), OtterError> {
    for source in [
        "function* g(){yield 1} globalThis.it=g()",
        "function* g(){yield 1} globalThis.it=g();it.next();it.next()",
        "function* g(){yield* [1,2]} globalThis.it=g();it.next()",
        "async function* g(){yield 1} globalThis.it=g();it.next()",
    ] {
        let mut rt = Runtime::new();
        rt.eval(SourceInput::from_javascript(source))?;
        assert!(
            rt.context()
                .global_object()?
                .snapshot_with_generators(&["it"], &["g"])
                .is_err(),
            "{source}"
        );
    }
    Ok(())
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test(flavor = "current_thread")]
async fn hot_generator_crosses_process_without_replaying_the_loop()
-> Result<(), Box<dyn std::error::Error>> {
    use otter_runtime::{
        JitSelection,
        embedding::{ResourceClass, WorkBudget, WorkBudgetExceededAction, WorkSliceDecision},
    };
    const INPUT: &str = "OTTER_SYNC_GENERATOR_CHECKPOINT";
    const SOURCE: &str = "function* sequence(n){starts++;const saved=hot(n);const extra=yield saved;return saved+extra}";
    let names = &["starts", "it"];
    let functions = &["sequence"];
    if let Some(path) = std::env::var_os(INPUT) {
        let bytes = std::fs::read(path)?;
        // The receiving process deliberately has no hot() binding.
        let template = Runtime::builder()
            .jit_selection(JitSelection::InterpreterOnly)
            .build_template(SourceInput::from_javascript(SOURCE), "receiver.js")?;
        let mut worker = template.build_from_generator_checkpoint(names, functions, &bytes)?;
        worker.force_gc()?;
        assert_eq!(
            worker
                .eval(SourceInput::from_javascript(
                    "const r=it.next(9);[starts,r.value,r.done].join(',')"
                ))?
                .completion_string(),
            "1,917513,true"
        );
        return Ok(());
    }
    let rt = Box::new(
        Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(JitSelection::ProductionTiered)
            .work_budget(WorkBudget {
                on_exceeded: WorkBudgetExceededAction::Yield,
                max_work_units_per_turn: Some(1024),
                ..WorkBudget::default()
            })
            .build()?,
    );
    let (rt, result) = rt
        .run_script_with_yields(
            SourceInput::from_javascript(format!(
                "function hot(n){{let sum=0;for(let i=0;i<n;i++)sum=(sum+(i&7))|0;return sum}}
         {SOURCE} globalThis.starts=0;globalThis.it=sequence(262144);it.next().value"
            )),
            "donor.js",
            |_| async { WorkSliceDecision::Resume },
        )
        .await;
    assert_eq!(result?.completion_string(), "917504");
    assert!(rt.work_budget_stats().optimized_osr_yields > 0);
    assert_eq!(
        rt.resource_account()
            .snapshot()
            .get(ResourceClass::WorkerStackBytes)
            .current(),
        0
    );
    let bytes = rt
        .context()
        .global_object()?
        .snapshot_with_generators(names, functions)?;
    drop(rt);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("generator.bin");
    std::fs::write(&path, bytes)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "hot_generator_crosses_process_without_replaying_the_loop",
            "--nocapture",
        ])
        .env(INPUT, path)
        .output()?;
    assert!(child.status.success(), "{child:?}");
    Ok(())
}

#[test]
fn two_iterators_share_one_receiver_environment_and_remain_distinct() -> Result<(), OtterError> {
    const CODE: &str =
        "function make(n){return function* counter(){const step=yield n;n+=step;return n}}";
    let mut rt = Runtime::new();
    rt.eval(SourceInput::from_javascript(format!(
        "{CODE} globalThis.count=make(10);globalThis.a=count();globalThis.b=count();a.next();b.next()"
    )))?;
    let bytes = rt
        .context()
        .global_object()?
        .snapshot_with_generators(&["a", "b"], &["count"])?;
    drop(rt);
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript(format!("{CODE} globalThis.count=make(0)")),
        "worker.js",
    )?;
    let mut worker = template.build_from_generator_checkpoint(&["a", "b"], &["count"], &bytes)?;
    worker.force_gc()?;
    assert_eq!(
        worker
            .eval(SourceInput::from_javascript(
                "[a!==b,a.next(12).value,b.next(20).value,count().next().value].join(',')"
            ))?
            .completion_string(),
        "true,22,42,42"
    );
    Ok(())
}

#[test]
fn cyclic_argument_reaches_the_same_iterator_across_loop_yields() -> Result<(), OtterError> {
    const CODE: &str =
        "function* step(box){let n=0;while(n<3){const amount=yield n;n+=amount}return box.it}";
    let mut rt = Runtime::new();
    rt.eval(SourceInput::from_javascript(format!(
        "{CODE} globalThis.box={{}};box.it=step(box);box.it.next()"
    )))?;
    let bytes = rt
        .context()
        .global_object()?
        .snapshot_with_generators(&["box"], &["step"])?;
    drop(rt);
    let template =
        Runtime::builder().build_template(SourceInput::from_javascript(CODE), "worker.js")?;
    let mut worker = template.build_from_generator_checkpoint(&["box"], &["step"], &bytes)?;
    worker.force_gc()?;
    assert_eq!(
        worker
            .eval(SourceInput::from_javascript(
                "[box.it.next(2).value,box.it.next(1).value===box.it,box.it.next().done].join(',')"
            ))?
            .completion_string(),
        "2,true,true"
    );
    Ok(())
}
