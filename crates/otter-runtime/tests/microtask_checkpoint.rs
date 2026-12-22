//! Host-controlled microtask checkpoint transfer.
//!
//! # Contents
//! Fresh-process callback rebinding, queue order and refusal boundaries.
//!
//! # Invariants
//! Neither capture nor restore executes jobs. Refusal preserves the donor.

use otter_runtime::embedding::{OtterError, Runtime, RuntimeGlobalValue as G, SourceInput};

#[test]
fn named_jobs_cross_process() -> Result<(), Box<dyn std::error::Error>> {
    const INPUT: &str = "OTTER_TEST_JOB_CHECKPOINT";
    let names = &["log"];
    let callbacks = &["a", "b"];
    if let Some(path) = std::env::var_os(INPUT) {
        let bytes = std::fs::read(path)?;
        let template = Runtime::builder().build_template(
            SourceInput::from_javascript(
                "function a(){log+='A'; queueMicrotask(()=>log+='!')}
             function b(){log+='B'}",
            ),
            "target.js",
        )?;
        assert!(
            Runtime::builder()
                .build_from_globals(names, &bytes)
                .is_err()
        );
        assert!(
            template
                .build_from_checkpoint(names, &["a"], &[], &bytes)
                .is_err()
        );
        let mut rt = template.build_from_checkpoint(names, &["b", "a"], &[], &bytes)?;
        assert!(rt.has_pending_work());
        assert_eq!(
            rt.context().global_object()?.get("log")?,
            Some(G::String("start".into()))
        );
        let before = rt.work_budget_stats().work_units_executed;
        assert!(before > 0);
        rt.force_gc()?;
        rt.run_microtasks()?;
        rt.run_microtasks()?;
        assert!(!rt.has_pending_work());
        assert!(rt.work_budget_stats().work_units_executed > before);
        assert_eq!(
            rt.context().global_object()?.get("log")?,
            Some(G::String("startABA!!".into()))
        );
        return Ok(());
    }
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.log='start';
         function a(){log+='donor'}
         function b(){log+='donor'}
         queueMicrotask(a);queueMicrotask(b);queueMicrotask(a);",
        ),
        "donor.js",
    )?;
    rt.force_gc()?;
    let global = rt.context().global_object()?;
    assert!(global.snapshot(names).is_err());
    assert!(global.snapshot_with_microtasks(names, &["b"]).is_err());
    let bytes = global.snapshot_with_microtasks(names, callbacks)?;
    assert!(rt.has_pending_work());
    drop(rt);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("queue.bin");
    std::fs::write(&path, bytes)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "named_jobs_cross_process", "--nocapture"])
        .env(INPUT, path)
        .output()?;
    assert!(child.status.success(), "{child:?}");
    Ok(())
}

#[test]
fn refusal_preserves_jobs_and_async_frames() -> Result<(), OtterError> {
    for code in [
        "Promise.resolve(1).then(inc).then(()=>{})",
        "Promise.resolve(1).then(inc).extra=1",
        "Promise.resolve(()=>{}).then(inc)",
        "(async()=>{await 1;inc()})()",
        "queueMicrotask(()=>inc())",
        "queueMicrotask(inc); globalThis.inc = function(){}",
    ] {
        let mut rt = Runtime::new();
        let source = format!("globalThis.n=0;function inc(){{n++}};{code}");
        rt.run_script_deferred(SourceInput::from_javascript(source), "async.js")?;
        assert!(
            rt.context()
                .global_object()?
                .snapshot_with_microtasks(&["n"], &["inc"])
                .is_err()
        );
        rt.force_gc()?;
        rt.run_microtasks()?;
        assert_eq!(
            rt.context().global_object()?.get("n")?,
            Some(G::Number(1.)),
            "{code}"
        );
    }
    Ok(())
}

#[test]
fn failed_drain_transfers_only_the_remaining_fifo() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.log='';
         function tail(){log+='t'}
         function nested(){log+='n'}
         queueMicrotask(()=>{log+='x';queueMicrotask(nested);throw Error('stop')});
         queueMicrotask(tail)",
        ),
        "error.js",
    )?;
    assert!(rt.run_microtasks().is_err());
    let names = &["log"];
    let callbacks = &["tail", "nested"];
    let bytes = rt
        .context()
        .global_object()?
        .snapshot_with_microtasks(names, callbacks)?;
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript("function tail(){log+='T'} function nested(){log+='N'}"),
        "resume.js",
    )?;
    let mut restored = template.build_from_checkpoint(names, callbacks, &[], &bytes)?;
    restored.run_microtasks()?;
    assert_eq!(
        restored.context().global_object()?.get("log")?,
        Some(G::String("xTN".into()))
    );
    Ok(())
}

#[test]
fn rejects_ambiguous_and_oversized_queues() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.n=0; function inc(){n++} globalThis.alias=inc;queueMicrotask(inc)",
        ),
        "alias.js",
    )?;
    assert!(
        rt.context()
            .global_object()?
            .snapshot_with_microtasks(&["n"], &["alias", "inc"])
            .is_err()
    );
    rt.run_microtasks()?;
    rt.run_script_deferred(
        SourceInput::from_javascript("for(let i=0;i<4097;i++)queueMicrotask(inc)"),
        "many.js",
    )?;
    assert!(
        rt.context()
            .global_object()?
            .snapshot_with_microtasks(&["n"], &["inc"])
            .is_err()
    );
    rt.run_microtasks()?;
    assert_eq!(
        rt.context().global_object()?.get("n")?,
        Some(G::Number(4098.))
    );
    Ok(())
}

#[test]
fn rejection_without_fifo_jobs_still_needs_a_checkpoint() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript("globalThis.n = 0; Promise.reject('unhandled')"),
        "reject.js",
    )?;
    assert!(rt.has_pending_work());
    assert!(!rt.run_one_microtask()?);
    assert!(rt.context().global_object()?.snapshot(&["n"]).is_err());
    rt.run_microtasks()?;
    assert!(!rt.has_pending_work());
    rt.context().global_object()?.snapshot(&["n"])?;
    Ok(())
}

#[test]
fn deferred_import_is_visible_to_the_host_loop() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.n=0; import('./missing-checkpoint-module.js').catch(()=>n++);",
        ),
        "import.js",
    )?;
    assert!(rt.has_pending_work());
    assert!(rt.context().global_object()?.snapshot(&["n"]).is_err());
    rt.run_microtasks()?;
    assert!(!rt.has_pending_work());
    assert_eq!(rt.context().global_object()?.get("n")?, Some(G::Number(1.)));
    Ok(())
}

#[test]
fn ready_reactions_cross_process() -> Result<(), Box<dyn std::error::Error>> {
    const INPUT: &str = "OTTER_TEST_PROMISE_CHECKPOINT";
    let names = &[
        "payload",
        "result",
        "alias",
        "failed",
        "log",
        "branch",
        "last",
        "recovered",
    ];
    let callbacks = &["transform", "fail", "mark", "double", "recover", "second"];
    if let Some(path) = std::env::var_os(INPUT) {
        let bytes = std::fs::read(path)?;
        let template = Runtime::builder().build_template(
            SourceInput::from_javascript(
                "function transform(arg){
                log += arg === payload && arg.self === arg ? 'A' : 'bad';
                return arg.n + 1;
             }
             function fail(arg){log+='B';throw arg}
             function double(n){log+='D';return n*2}
             function second(n){log+='S';return n}
             function recover(s){log+='R';return s+'!'}
             function mark(){log+='M'}",
            ),
            "target.js",
        )?;
        assert!(
            template
                .build_from_checkpoint(names, callbacks, &[], &bytes)
                .is_err()
        );
        assert!(
            template
                .build_from_checkpoint(names, &[], callbacks, &bytes)
                .is_err()
        );
        assert!(
            template
                .build_from_checkpoint(names, &["mark"], &["transform", "fail"], &bytes)
                .is_err()
        );
        let mut rt = template.build_from_checkpoint(
            names,
            &["mark"],
            &["transform", "fail", "double", "recover", "second"],
            &bytes,
        )?;
        rt.force_gc()?;
        assert_eq!(
            rt.context().global_object()?.get("log")?,
            Some(G::String(String::new()))
        );
        rt.run_microtasks()?;
        rt.force_gc()?;
        rt.run_script(
            SourceInput::from_javascript(
                "if (result !== alias || !(result instanceof Promise)) throw Error('identity');
             result.then(n=>log+=n);failed.catch(s=>log+=s);
             branch.then(n=>log+=n);last.then(n=>log+=n);recovered.then(s=>log+=s)",
            ),
            "observe.js",
        )?;
        assert_eq!(
            rt.context().global_object()?.get("log")?,
            Some(G::String("AMBDSDR42oops8484oops!".into()))
        );
        return Ok(());
    }
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.payload={n:41}; payload.self=payload;globalThis.log='';
         function transform(){log+='donor'} function fail(){} function mark(){}
         globalThis.result=Promise.resolve(payload).then(transform);
         function double(){} function second(){} function recover(){}
         globalThis.alias=result;
         globalThis.branch=result.then(double,recover);
         alias.then(second);
         globalThis.last=result.then().then(double);
         queueMicrotask(mark);
         globalThis.failed=Promise.reject('oops').catch(fail);
         globalThis.recovered=failed.then(second).catch(recover)",
        ),
        "donor.js",
    )?;
    rt.force_gc()?;
    let bytes = rt
        .context()
        .global_object()?
        .snapshot_with_microtasks(names, callbacks)?;
    drop(rt);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reaction.bin");
    std::fs::write(&path, bytes)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "ready_reactions_cross_process", "--nocapture"])
        .env(INPUT, path)
        .output()?;
    assert!(child.status.success(), "{child:?}");
    Ok(())
}

#[test]
fn chain_limits_count_subscriptions_and_preserve_the_donor() -> Result<(), OtterError> {
    let mut donor = Runtime::new();
    donor.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.n=0;function inc(){n++}
         globalThis.tail=Promise.resolve().then(inc);
         for(let i=0;i<4095;i++)tail=tail.then(inc)",
        ),
        "deep.js",
    )?;
    let names = &["n", "tail"];
    let handlers = &["inc"];
    let bytes = donor
        .context()
        .global_object()?
        .snapshot_with_microtasks(names, handlers)?;
    donor.run_script_deferred(
        SourceInput::from_javascript("tail.then(inc)"),
        "overflow.js",
    )?;
    assert!(
        donor
            .context()
            .global_object()?
            .snapshot_with_microtasks(names, handlers)
            .is_err()
    );
    donor.run_microtasks()?;
    assert_eq!(
        donor.context().global_object()?.get("n")?,
        Some(G::Number(4097.))
    );
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript("function inc(){n++}"),
        "handlers.js",
    )?;
    let mut restored = template.build_from_checkpoint(names, &[], handlers, &bytes)?;
    restored.force_gc()?;
    restored.run_microtasks()?;
    assert_eq!(
        restored.context().global_object()?.get("n")?,
        Some(G::Number(4096.))
    );
    Ok(())
}

#[test]
fn await_crosses_process_without_replaying_prefix() -> Result<(), Box<dyn std::error::Error>> {
    use otter_runtime::embedding::{WorkBudget, WorkBudgetExceededAction};
    const INPUT: &str = "OTTER_AWAIT_CHECKPOINT_TEST";
    const SPENT: &str = "OTTER_AWAIT_SPENT";
    const BODY: &str =
        "async function work(x){starts++; const saved=x+1; const y=await x; return saved+y;}";
    let names = &["starts", "out", "observed"];
    if let Some(path) = std::env::var_os(INPUT) {
        let bytes = std::fs::read(path)?;
        let template = Runtime::builder().build_template(
            SourceInput::from_javascript(format!("function observe(n){{observed=n}} {BODY}")),
            "receiver.js",
        )?;
        assert!(
            template
                .build_from_checkpoint(names, &["work"], &["observe", "work"], &bytes)
                .is_err()
        );
        let wrong = Runtime::builder().build_template(
            SourceInput::from_javascript(format!(
                "function observe(n){{observed=n}} {}",
                BODY.replace("x+1", "x+2")
            )),
            "wrong.js",
        )?;
        assert!(
            wrong
                .build_from_async_checkpoint(names, &[], &["observe"], &["work"], &bytes)
                .is_err()
        );
        let spent: u64 = std::env::var(SPENT)?.parse()?;
        let limited = Runtime::builder()
            .work_budget(WorkBudget {
                max_total_work_units: Some(spent - 1),
                on_exceeded: WorkBudgetExceededAction::Reject,
                ..WorkBudget::default()
            })
            .build_template(
                SourceInput::from_javascript(format!("function observe(n){{observed=n}} {BODY}")),
                "receiver.js",
            )?;
        assert!(
            limited
                .build_from_async_checkpoint(names, &[], &["observe"], &["work"], &bytes)
                .is_err()
        );
        let mut rt =
            template.build_from_async_checkpoint(names, &[], &["observe"], &["work"], &bytes)?;
        assert_eq!(rt.work_budget_stats().work_units_executed, spent);
        rt.force_gc()?;
        assert_eq!(
            rt.context().global_object()?.get("observed")?,
            Some(G::Number(0.))
        );
        rt.run_microtasks()?;
        rt.run_microtasks()?;
        assert!(rt.work_budget_stats().work_units_executed > spent);
        assert_eq!(
            rt.context().global_object()?.get("starts")?,
            Some(G::Number(1.))
        );
        assert_eq!(
            rt.context().global_object()?.get("observed")?,
            Some(G::Number(41.))
        );
        return Ok(());
    }
    let mut rt = Runtime::new();
    rt.run_script_deferred(SourceInput::from_javascript(format!(
        "{BODY} function observe(n){{observed=-1}} globalThis.starts=0;globalThis.observed=0;globalThis.out=work(20);out.then(observe)"
    )), "sender.js")?;
    rt.force_gc()?;
    let global = rt.context().global_object()?;
    assert!(
        global
            .snapshot_with_microtasks(names, &["work", "observe"])
            .is_err()
    );
    let bytes = global.snapshot_with_async_frames(names, &["observe"], &["work"])?;
    let spent = rt.work_budget_stats().work_units_executed;
    assert!(spent > 0);
    drop(rt);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("async.bin");
    std::fs::write(&path, bytes)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "await_crosses_process_without_replaying_prefix",
            "--nocapture",
        ])
        .env(SPENT, spent.to_string())
        .env(INPUT, path)
        .output()?;
    assert!(child.status.success(), "{child:?}");
    Ok(())
}

#[test]
fn rejected_await_settles_through_restored_catch() -> Result<(), OtterError> {
    const BODY: &str = "async function work(){ await failure; observed='unexpected'; }";
    let mut rt = Runtime::new();
    rt.run_script_deferred(SourceInput::from_javascript(format!(
        "{BODY} function caught(s){{observed=s}} globalThis.observed='';globalThis.failure=Promise.reject('reason');globalThis.out=work();out.catch(caught);"
    )), "sender.js")?;
    let names = &["observed", "out"];
    let bytes =
        rt.context()
            .global_object()?
            .snapshot_with_async_frames(names, &["caught"], &["work"])?;
    drop(rt);
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript(format!("{BODY} function caught(s){{observed=s}}")),
        "target.js",
    )?;
    let mut target =
        template.build_from_async_checkpoint(names, &[], &["caught"], &["work"], &bytes)?;
    target.force_gc()?;
    target.run_microtasks()?;
    assert_eq!(
        target.context().global_object()?.get("observed")?,
        Some(G::String("reason".into()))
    );
    Ok(())
}

#[test]
fn checkpoint_again_at_second_await() -> Result<(), OtterError> {
    const BODY: &str = "async function work(x){steps++; const a=await x; steps++; const b=await (a+2); steps++; return a+b;}";
    let names = &["steps", "out", "answer"];
    let mut donor = Runtime::new();
    donor.run_script_deferred(SourceInput::from_javascript(format!(
        "{BODY} function done(n){{answer=n}} globalThis.steps=0;globalThis.answer=0;globalThis.out=work(20);out.then(done)"
    )), "donor.js")?;
    let first = donor
        .context()
        .global_object()?
        .snapshot_with_async_frames(names, &["done"], &["work"])?;
    drop(donor);
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript(format!("function done(n){{answer=n}} {BODY}")),
        "target.js",
    )?;
    let restore = |bytes: &[u8]| {
        template.build_from_async_checkpoint(names, &[], &["done"], &["work"], bytes)
    };
    let mut middle = restore(&first)?;
    assert!(middle.run_one_microtask()?);
    middle.force_gc()?;
    let global = middle.context().global_object()?;
    assert_eq!(global.get("steps")?, Some(G::Number(2.)));
    let mut second = global.snapshot_with_async_frames(names, &["done"], &["work"])?;
    drop(middle);
    let mut target = restore(&second)?;
    target.force_gc()?;
    target.run_microtasks()?;
    assert_eq!(
        target.context().global_object()?.get("steps")?,
        Some(G::Number(3.))
    );
    assert_eq!(
        target.context().global_object()?.get("answer")?,
        Some(G::Number(42.))
    );

    // The ordinal follows the source and length-prefixed layout.
    let layout = second
        .windows(BODY.len())
        .position(|s| s == BODY.as_bytes())
        .unwrap()
        + BODY.len();
    let offset =
        layout + 4 + u32::from_le_bytes(second[layout..layout + 4].try_into().unwrap()) as usize;
    assert_eq!(&second[offset..offset + 4], &1u32.to_le_bytes());
    second[offset..offset + 4].copy_from_slice(&2u32.to_le_bytes());
    assert!(restore(&second).is_err());
    Ok(())
}

#[test]
fn pending_await_follows_its_producer_in_subscription_order() -> Result<(), OtterError> {
    const BODY: &str =
        "async function work(p,x){starts++; const y=await p; log+='W'; return y+x.n;}";
    let names = &["starts", "log", "out", "p"];
    let handlers = &["produce", "before", "after", "done", "caught"];
    let mut donor = Runtime::new();
    donor.run_script_deferred(SourceInput::from_javascript(format!(
        "{BODY} function produce(n){{return n}} function before(){{}} function after(){{}}
         function done(){{}} function caught(){{}}
         globalThis.starts=0;globalThis.log='';globalThis.p=Promise.resolve(40).then(produce);
         p.then(before,before);globalThis.out=work(p,{{n:2}});p.then(after,after);out.then(done,caught);"
    )), "donor.js")?;
    donor.force_gc()?;
    let global = donor.context().global_object()?;
    assert!(global.snapshot_with_microtasks(names, handlers).is_err());
    let bytes = global.snapshot_with_async_frames(names, handlers, &["work"])?;
    donor.run_microtasks()?;
    assert_eq!(
        donor.context().global_object()?.get("log")?,
        Some(G::String("W".into()))
    );
    drop(donor);
    for (produce, expected) in [("return n", "BWA42"), ("throw 'bad'", "BAbad")] {
        let template = Runtime::builder().build_template(SourceInput::from_javascript(format!(
            "function produce(n){{{produce}}} function before(){{log+='B'}} function after(){{log+='A'}}
             function done(n){{log+=n}} function caught(e){{log+=e}} {BODY}"
        )), "receiver.js")?;
        assert!(
            template
                .build_from_checkpoint(names, &[], handlers, &bytes)
                .is_err()
        );
        let mut target =
            template.build_from_async_checkpoint(names, &[], handlers, &["work"], &bytes)?;
        target.force_gc()?;
        assert_eq!(
            target.context().global_object()?.get("log")?,
            Some(G::String(String::new()))
        );
        target.run_microtasks()?;
        assert_eq!(
            target.context().global_object()?.get("log")?,
            Some(G::String(expected.into()))
        );
        assert_eq!(
            target.context().global_object()?.get("starts")?,
            Some(G::Number(1.))
        );
    }
    Ok(())
}

#[test]
fn pending_await_requires_a_portable_producer() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.n=0;globalThis.p=new Promise(resolve=>globalThis.finish=resolve);
         async function work(){n=await p} globalThis.out=work();",
        ),
        "pending.js",
    )?;
    assert!(
        rt.context()
            .global_object()?
            .snapshot_with_async_frames(&["p", "out", "n"], &[], &["work"])
            .is_err()
    );
    rt.eval(SourceInput::from_javascript("finish(42)"))?;
    assert_eq!(
        rt.context().global_object()?.get("n")?,
        Some(G::Number(42.))
    );
    Ok(())
}

#[test]
fn await_handlers_preserve_locals_and_abrupt_completions() -> Result<(), OtterError> {
    for (body, expected) in [
        (
            "const x=40;try{await failure} catch(e){return x+e} finally{log+='F'}",
            "F42",
        ),
        ("try{return 42}finally{await 1;log+='F'}", "F42"),
        ("try{throw 42}finally{await 1;log+='F'}", "FE42"),
        (
            "try{throw 40}catch(e){const y=await 2;return e+y}finally{log+='F'}",
            "F42",
        ),
        (
            "try{try{await failure}finally{log+='I'}}catch(e){return e+40}finally{log+='F'}",
            "IF42",
        ),
        (
            "let i=0;let sum=0;const n=14;while(i<3){i++;try{sum+=await n}finally{log+='F'}}return sum",
            "FFF42",
        ),
        (
            "let i=0;let j=0;let sum=0;while(i<2){i++;j=0;while(j<3){j++;sum+=await 7}}return sum",
            "42",
        ),
        ("try{return 1}finally{await failure}", "E2"),
    ] {
        let code = format!(
            "async function work(){{{body}}} function done(x){{log+=x}} function fail(x){{log+='E'+x}}"
        );
        let setup = if body.contains("failure") {
            "globalThis.failure=Promise.reject(2);"
        } else {
            ""
        };
        let mut rt = Runtime::new();
        rt.run_script_deferred(
            SourceInput::from_javascript(format!(
                "{code} {setup} globalThis.log='';globalThis.out=work();out.then(done,fail)"
            )),
            "donor.js",
        )?;
        let names = &["log", "out"];
        let handlers = &["done", "fail"];
        let bytes = rt
            .context()
            .global_object()?
            .snapshot_with_async_frames(names, handlers, &["work"])
            .unwrap_or_else(|err| panic!("{body}: {err}"));
        rt.run_microtasks()?;
        assert_eq!(
            rt.context().global_object()?.get("log")?,
            Some(G::String(expected.into())),
            "{body}"
        );
        drop(rt);
        let template =
            Runtime::builder().build_template(SourceInput::from_javascript(code), "target.js")?;
        let mut target =
            template.build_from_async_checkpoint(names, &[], handlers, &["work"], &bytes)?;
        target.force_gc()?;
        target.run_microtasks()?;
        assert_eq!(
            target.context().global_object()?.get("log")?,
            Some(G::String(expected.into())),
            "{body}"
        );
    }
    Ok(())
}

#[test]
fn pending_handler_keeps_both_paths_and_checks_landing_layout() -> Result<(), OtterError> {
    const BODY: &str = "async function work(){const a=40;const b=39;try{const y=await p;answer=a+y}catch(e){answer=b+e}finally{runs++}}";
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(format!(
            "{BODY} function produce(){{return 2}} globalThis.answer=0;globalThis.runs=0;
        globalThis.p=Promise.resolve().then(produce);globalThis.out=work();"
        )),
        "donor.js",
    )?;
    let names = &["answer", "runs", "out"];
    let bytes =
        rt.context()
            .global_object()?
            .snapshot_with_async_frames(names, &["produce"], &["work"])?;
    drop(rt);
    for (action, expected) in [("return 2", 42.), ("throw 2", 41.)] {
        let template = Runtime::builder().build_template(
            SourceInput::from_javascript(format!("function produce(){{{action}}} {BODY}")),
            "target.js",
        )?;
        let restore = |data: &[u8]| {
            template.build_from_async_checkpoint(names, &[], &["produce"], &["work"], data)
        };
        let mut broken = bytes.clone();
        let landing = broken.windows(2).position(|w| w == b" h").unwrap() + 2;
        broken[landing] ^= 1;
        assert!(restore(&broken).is_err());
        let mut target = restore(&bytes)?;
        target.force_gc()?;
        target.run_microtasks()?;
        assert_eq!(
            target.context().global_object()?.get("answer")?,
            Some(G::Number(expected))
        );
        assert_eq!(
            target.context().global_object()?.get("runs")?,
            Some(G::Number(1.))
        );
    }
    Ok(())
}

#[test]
fn repeated_loop_await_keeps_values_read_only_on_the_next_iteration() -> Result<(), OtterError> {
    const BODY: &str = "async function work(x){
        let i=0;let sum=0;const step=x.amount;
        while(i<3){i++;starts++;const v=await step;sum+=v}
        answer=sum;
    }";
    let names = &["starts", "answer", "out"];
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(format!(
            "{BODY} globalThis.starts=0;globalThis.answer=0;globalThis.out=work({{amount:14}})"
        )),
        "loop.js",
    )?;
    let template =
        Runtime::builder().build_template(SourceInput::from_javascript(BODY), "receiver.js")?;
    for iteration in 1..=3 {
        let global = rt.context().global_object()?;
        assert_eq!(global.get("starts")?, Some(G::Number(iteration as f64)));
        let bytes = global.snapshot_with_async_frames(names, &[], &["work"])?;
        drop(rt);
        rt = template.build_from_async_checkpoint(names, &[], &[], &["work"], &bytes)?;
        rt.force_gc()?;
        if iteration < 3 {
            assert!(rt.run_one_microtask()?);
        } else {
            rt.run_microtasks()?;
        }
    }
    assert_eq!(
        rt.context().global_object()?.get("answer")?,
        Some(G::Number(42.))
    );
    assert_eq!(
        rt.context().global_object()?.get("starts")?,
        Some(G::Number(3.))
    );
    Ok(())
}

#[test]
fn unsupported_frames_remain_resumable_locally() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.n=0;async function two(){await 1;const inc=()=>n++;inc();inc()} two();",
        ),
        "two.js",
    )?;
    assert!(
        rt.context()
            .global_object()?
            .snapshot_with_async_frames(&["n"], &[], &["two"])
            .is_err()
    );
    rt.run_microtasks()?;
    assert_eq!(rt.context().global_object()?.get("n")?, Some(G::Number(2.)));
    Ok(())
}

#[test]
fn async_captures_share_bindings_across_ready_and_pending_frames() -> Result<(), OtterError> {
    const SOURCE: &str = "
        function make(x, obj) {
            globalThis.first = async function first(){ const y=await 1; x+=y; log += x; return obj }
            globalThis.second = async function second(p){ const y=await p; x+=y; log += x; return obj }
            globalThis.read = function(){return x}
        }
        function produce(v){return v}
        function done(v){log += v === data ? 'Y' : 'N'}
    ";
    let source = SOURCE;
    let names = &["log", "data", "p", "a", "b"];
    let handlers = &["produce", "done"];
    let frames = &["first", "second"];
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(format!(
            "{source}
        globalThis.log='';globalThis.data={{n:3}};make(39,data);
        globalThis.p=Promise.resolve(2).then(produce);
        globalThis.a=first();globalThis.b=second(p);a.then(done);b.then(done)"
        )),
        "donor.js",
    )?;
    rt.force_gc()?;
    let bytes = rt
        .context()
        .global_object()?
        .snapshot_with_async_frames(names, handlers, frames)?;
    drop(rt);
    for (setup, valid) in [
        ("make(0,null)", true),
        (
            "make(0,null);let saved=first;make(0,null);globalThis.first=saved",
            false,
        ),
    ] {
        let template = Runtime::builder().build_template(
            SourceInput::from_javascript(format!("{source} {setup}")),
            "target.js",
        )?;
        let restored = template.build_from_async_checkpoint(names, &[], handlers, frames, &bytes);
        if !valid {
            assert!(restored.is_err());
            continue;
        }
        let mut target = restored?;
        target.force_gc()?;
        target.run_microtasks()?;
        target.eval(SourceInput::from_javascript("log+=':'+read()"))?;
        assert_eq!(
            target.context().global_object()?.get("log")?,
            Some(G::String("4042YY:42".into()))
        );
    }
    Ok(())
}

#[test]
fn async_capture_refuses_unrelated_and_nonportable_slots() -> Result<(), OtterError> {
    for setup in [
        "function make(x,secret){globalThis.peek=()=>secret;return async function work(){await 1;n=x}}globalThis.work=make(42,'private')",
        "function make(x){return async function work(){await 1;n=x.answer}}globalThis.work=make({answer:42,fn:()=>0})",
    ] {
        let mut rt = Runtime::new();
        rt.run_script_deferred(
            SourceInput::from_javascript(format!("{setup};globalThis.n=0;globalThis.out=work()")),
            "donor.js",
        )?;
        assert!(
            rt.context()
                .global_object()?
                .snapshot_with_async_frames(&["n", "out"], &[], &["work"])
                .is_err()
        );
        rt.run_microtasks()?;
        assert_eq!(
            rt.context().global_object()?.get("n")?,
            Some(G::Number(42.))
        );
    }
    Ok(())
}

#[test]
fn independent_async_invocations_keep_distinct_environments() -> Result<(), OtterError> {
    let source = "function make(x){return async function work(){await 0;log+=x}}";
    let names = &["log"];
    let frames = &["a", "b"];
    let mut donor = Runtime::new();
    donor.run_script_deferred(
        SourceInput::from_javascript(format!(
            "{source} globalThis.log='';globalThis.a=make('A');globalThis.b=make('B');a();b()"
        )),
        "donor.js",
    )?;
    let bytes = donor
        .context()
        .global_object()?
        .snapshot_with_async_frames(names, &[], frames)?;
    drop(donor);
    for (factory, valid) in [
        (source, true),
        (
            "function make(v){let x=v;return async function work(){await 0;log+=x}}",
            false,
        ),
    ] {
        let template = Runtime::builder().build_template(
            SourceInput::from_javascript(format!(
                "{factory} globalThis.a=make('');globalThis.b=make('')"
            )),
            "target.js",
        )?;
        let restored = template.build_from_async_checkpoint(names, &[], &[], frames, &bytes);
        if !valid {
            assert!(restored.is_err());
            continue;
        }
        let mut target = restored?;
        target.force_gc()?;
        target.run_microtasks()?;
        assert_eq!(
            target.context().global_object()?.get("log")?,
            Some(G::String("AB".into()))
        );
    }
    Ok(())
}

#[test]
fn nested_async_environments_preserve_parent_identity() -> Result<(), Box<dyn std::error::Error>> {
    const INPUT: &str = "OTTER_TEST_LEXICAL_CHECKPOINTS";
    const FACTORY: &str = "
        function outer(total){
            return function inner(step){
                return async function work(p){
                    const y=await p;
                    step+=y;
                    total+=step;
                    log+=step+'/'+total+',';
                }
            }
        }
        function produce(n){return n}
    ";
    let names = &["log", "p"];
    let handlers = &["produce"];
    let frames = &["a", "b"];
    let Some(dir) = std::env::var_os(INPUT) else {
        let dir = tempfile::tempdir()?;
        for shared in [true, false] {
            let factory = if shared { "make" } else { "outer(20)" };
            let mut donor = Runtime::new();
            donor.run_script_deferred(
                SourceInput::from_javascript(format!(
                    "{FACTORY} const make=outer(10);globalThis.a=make(1);globalThis.b={factory}(2);
             globalThis.log='';globalThis.p=Promise.resolve(3).then(produce);a(1);b(p);"
                )),
                "donor.js",
            )?;
            donor.force_gc()?;
            let bytes = donor
                .context()
                .global_object()?
                .snapshot_with_async_frames(names, handlers, frames)?;
            drop(donor);
            std::fs::write(dir.path().join(format!("{shared}.bin")), bytes)?;
        }
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "nested_async_environments_preserve_parent_identity",
                "--nocapture",
            ])
            .env(INPUT, dir.path())
            .output()?;
        assert!(child.status.success(), "{child:?}");
        return Ok(());
    };
    for shared in [true, false] {
        let bytes = std::fs::read(std::path::Path::new(&dir).join(format!("{shared}.bin")))?;
        for same in [true, false] {
            let second = if same { "make" } else { "outer(0)" };
            let template = Runtime::builder().build_template(
                SourceInput::from_javascript(format!(
                    "{FACTORY} const make=outer(0);globalThis.a=make(0);globalThis.b={second}(0);"
                )),
                "target.js",
            )?;
            let restored =
                template.build_from_async_checkpoint(names, &[], handlers, frames, &bytes);
            if shared != same {
                assert!(restored.is_err());
                continue;
            }
            let mut target = restored?;
            target.force_gc()?;
            target.run_microtasks()?;
            let expected = if shared { "2/12,5/17," } else { "2/12,5/25," };
            assert_eq!(
                target.context().global_object()?.get("log")?,
                Some(G::String(expected.into()))
            );
        }
    }
    Ok(())
}

#[test]
fn heap_failure_installing_captured_data_discards_the_queued_frame() -> Result<(), OtterError> {
    use otter_runtime::embedding::{ResourceAccount, ResourceClass, ResourceLimits};
    const SOURCE: &str =
        "function make(text){return async function work(){await 0;answer=text.length}}";
    const SIZE: usize = 5 << 20;
    const CAP: u64 = 4 << 20;
    let names = &["answer", "out"];
    let mut donor = Runtime::new();
    donor.define_global("payload", "a".repeat(SIZE))?;
    donor.run_script_deferred(
        SourceInput::from_javascript(format!(
            "{SOURCE} globalThis.work=make(payload);globalThis.answer=0;globalThis.out=work()"
        )),
        "donor.js",
    )?;
    let bytes = donor
        .context()
        .global_object()?
        .snapshot_with_async_frames(names, &[], &["work"])?;
    drop(donor);
    let account = ResourceAccount::new(ResourceLimits::builder().build());
    let template = |cap| {
        Runtime::builder()
            .max_heap_bytes(cap)
            .resource_account(account.clone())
            .build_template(
                SourceInput::from_javascript(format!("{SOURCE} globalThis.work=make('')")),
                "receiver.js",
            )
    };
    let small = template(CAP)?;
    drop(small.build()?);
    let baseline = account.snapshot();
    for _ in 0..2 {
        let error = small
            .build_from_async_checkpoint(names, &[], &[], &["work"], &bytes)
            .expect_err("payload exceeds heap cap");
        assert!(
            matches!(
                error,
                OtterError::OutOfMemory { requested_bytes, heap_limit_bytes: CAP }
                    if requested_bytes >= SIZE as u64
            ),
            "{error:?}"
        );
        let after = account.snapshot();
        for class in ResourceClass::ALL {
            assert_eq!(
                after.get(class).current(),
                baseline.get(class).current(),
                "{class}"
            );
        }
    }
    let fresh = small.build()?;
    assert!(!fresh.has_pending_work());
    assert!(!fresh.context().global_object()?.has("answer"));
    drop(fresh);
    let mut target =
        template(32 << 20)?.build_from_async_checkpoint(names, &[], &[], &["work"], &bytes)?;
    target.force_gc()?;
    target.run_microtasks()?;
    assert_eq!(
        target.context().global_object()?.get("answer")?,
        Some(G::Number(SIZE as f64))
    );
    Ok(())
}

#[test]
fn one_job_leaves_the_tail_before_nested_jobs_even_after_failure() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.log='';
         queueMicrotask(()=>{log+='a';queueMicrotask(()=>log+='c')});
         queueMicrotask(()=>{log+='b';throw Error('stop')})",
        ),
        "step.js",
    )?;
    assert!(rt.run_one_microtask()?);
    rt.force_gc()?;
    assert_eq!(
        rt.context().global_object()?.get("log")?,
        Some(G::String("a".into()))
    );
    assert!(rt.run_one_microtask().is_err());
    rt.force_gc()?;
    assert!(rt.run_one_microtask()?);
    assert!(!rt.run_one_microtask()?);
    assert_eq!(
        rt.context().global_object()?.get("log")?,
        Some(G::String("abc".into()))
    );
    Ok(())
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test(flavor = "current_thread")]
async fn optimized_work_moves_between_workers_at_successive_awaits() -> Result<(), OtterError> {
    use otter_runtime::JitSelection;
    use otter_runtime::embedding::{
        ResourceClass, WorkBudget, WorkBudgetExceededAction, WorkSliceDecision,
    };
    const BODY: &str = "
        function hot(n) {
            let total=0;
            for(let i=0;i<n;i++) total=(total+(i&7))|0;
            return total;
        }
        async function work(){
            steps++;
            const first=await hot(262144);
            steps++;
            const second=await hot(262144);
            steps++;
            answer=first+second;
        }";
    const NAMES: &[&str] = &["steps", "answer", "out"];
    let builder = || {
        Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(JitSelection::ProductionTiered)
            .work_budget(WorkBudget {
                on_exceeded: WorkBudgetExceededAction::Yield,
                max_work_units_per_turn: Some(1024),
                ..WorkBudget::default()
            })
    };
    let resume = |_| async { WorkSliceDecision::Resume };
    let donor = Box::new(builder().build()?);
    let (donor, result) = donor
        .run_script_deferred_with_yields(
            SourceInput::from_javascript(format!(
                "{BODY} globalThis.steps=0;globalThis.answer=0;globalThis.out=work()"
            )),
            "donor.js",
            resume,
        )
        .await;
    result?;
    assert!(donor.work_budget_stats().optimized_osr_yields > 0);
    assert_eq!(
        donor
            .resource_account()
            .snapshot()
            .get(ResourceClass::WorkerStackBytes)
            .current(),
        0
    );
    let spent = donor.work_budget_stats().work_units_executed;
    let first = donor
        .context()
        .global_object()?
        .snapshot_with_async_frames(NAMES, &[], &["work"])?;
    drop(donor);

    let (second, charged) = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let template = builder()
                        .build_template(SourceInput::from_javascript(BODY), "worker.js")?;
                    let mut worker = Box::new(template.build_from_async_checkpoint(
                        NAMES,
                        &[],
                        &[],
                        &["work"],
                        &first,
                    )?);
                    assert_eq!(worker.work_budget_stats().work_units_executed, spent);
                    worker.force_gc()?;
                    let (worker, result) = worker.run_one_microtask_with_yields(resume).await;
                    assert!(result?);
                    let stats = worker.work_budget_stats();
                    assert!(stats.optimized_osr_yields > 0);
                    assert!(stats.work_units_executed > spent);
                    assert_eq!(
                        worker
                            .resource_account()
                            .snapshot()
                            .get(ResourceClass::WorkerStackBytes)
                            .current(),
                        0
                    );
                    let global = worker.context().global_object()?;
                    assert_eq!(global.get("steps")?, Some(G::Number(2.)));
                    assert_eq!(global.get("answer")?, Some(G::Number(0.)));
                    let bytes = global.snapshot_with_async_frames(NAMES, &[], &["work"])?;
                    Ok::<_, OtterError>((bytes, stats.work_units_executed))
                })
        })
        .unwrap()
        .join()
        .unwrap()?;
    let template = builder().build_template(SourceInput::from_javascript(BODY), "final.js")?;
    let mut target = template.build_from_async_checkpoint(NAMES, &[], &[], &["work"], &second)?;
    assert_eq!(target.work_budget_stats().work_units_executed, charged);
    target.force_gc()?;
    target.run_microtasks()?;
    let global = target.context().global_object()?;
    assert_eq!(global.get("steps")?, Some(G::Number(3.)));
    assert_eq!(global.get("answer")?, Some(G::Number(1835008.)));
    Ok(())
}

#[test]
fn resumed_call_uses_receiver_function_and_all_live_arguments() -> Result<(), OtterError> {
    const BODY: &str = "async function work(x,y){const a=prefix(x);await y;answer=combine(x,y,a)}";
    let names = &["starts", "answer", "out"];
    let mut donor = Runtime::new();
    donor.run_script_deferred(
        SourceInput::from_javascript(format!(
            "function prefix(x){{starts++;return x+10}} {BODY}
         globalThis.starts=0;globalThis.answer=0;globalThis.out=work(2,3)"
        )),
        "sender.js",
    )?;
    let bytes = donor
        .context()
        .global_object()?
        .snapshot_with_async_frames(names, &[], &["work"])?;
    drop(donor);
    let template = Runtime::builder().build_template(
        SourceInput::from_javascript(format!(
            "function combine(x,y,a){{return 100*x+10*y+a}} {BODY}"
        )),
        "worker.js",
    )?;
    let mut worker = template.build_from_async_checkpoint(names, &[], &[], &["work"], &bytes)?;
    worker.force_full_gc();
    assert!(worker.run_one_microtask()?);
    let global = worker.context().global_object()?;
    assert_eq!(global.get("starts")?, Some(G::Number(1.)));
    assert_eq!(global.get("answer")?, Some(G::Number(242.)));
    Ok(())
}
