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
    const INPUT: &str = "OTTER_AWAIT_CHECKPOINT_TEST";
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
        let mut rt =
            template.build_from_async_checkpoint(names, &[], &["observe"], &["work"], &bytes)?;
        rt.force_gc()?;
        assert_eq!(
            rt.context().global_object()?.get("observed")?,
            Some(G::Number(0.))
        );
        rt.run_microtasks()?;
        rt.run_microtasks()?;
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
    // Stop the drain between the first resume and the job it enqueues.
    middle.run_script_deferred(
        SourceInput::from_javascript("queueMicrotask(()=>{throw 'pause'})"),
        "pause.js",
    )?;
    assert!(middle.run_microtasks().is_err());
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
fn unsupported_frames_remain_resumable_locally() -> Result<(), OtterError> {
    let mut rt = Runtime::new();
    rt.run_script_deferred(
        SourceInput::from_javascript(
            "globalThis.n=0;async function two(){try{await 1;n++;await 2;n++}finally{n+=0}} two();",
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
