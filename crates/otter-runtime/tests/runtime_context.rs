//! Default-realm reads and portable snapshots.
//!
//! # Contents
//! Primitive access, fresh-process restore and malformed input rejection.
//!
//! # Invariants
//! Reading a data property cannot invoke guest code. A restored graph
//! survives collection after the donor runtime has been dropped.

use otter_runtime::embedding::{OtterError, Runtime, RuntimeGlobalValue as G, SourceInput};

#[test]
fn default_context_reads_owned_properties() -> Result<(), OtterError> {
    let runtime = Runtime::new();
    let context = runtime.context();
    let global = context.global_object()?;
    assert!(global.has("Object"));
    assert_eq!(global.get("undefined")?, Some(G::Undefined));
    assert_eq!(global.get("missing")?, None);
    assert_eq!(global.get("toString")?, None);
    assert!(global.get("Object").is_err());
    Ok(())
}

#[test]
fn data_access_never_invokes_guest_code() -> Result<(), OtterError> {
    let mut rt = Runtime::builder().build()?;
    rt.define_global("a.b", "привет")?;
    rt.define_global("counter", 42)?;
    rt.run_script(
        SourceInput::from_javascript(
            r#"
        Object.defineProperty(globalThis, 'guard', {get(){counter++; return 1}});
        globalThis.globalThis = {};
    "#,
        ),
        "context.js",
    )?;
    rt.force_gc()?;
    let global = rt.context().global_object()?;
    assert!(global.get("guard").is_err());
    assert_eq!(global.get("counter")?, Some(G::Number(42.)));
    assert_eq!(global.get("a.b")?, Some(G::String("привет".into())));
    assert!(rt.define_global("undefined", 1).is_err());
    rt.interrupt_handle().interrupt();
    assert!(matches!(
        rt.context().global_object(),
        Err(OtterError::Interrupted)
    ));
    Ok(())
}

#[test]
fn ordinary_records_survive_repeated_checkpoints() -> Result<(), OtterError> {
    let names = &["state", "alias"];
    let mut runtime = Runtime::new();
    runtime.eval(SourceInput::from_javascript(
        "globalThis.alias={value:40};globalThis.state={item:alias,other:alias};state.self=state;",
    ))?;
    for _ in 0..3 {
        let bytes = runtime.context().global_object()?.snapshot(names)?;
        runtime = Runtime::builder().build_from_globals(names, &bytes)?;
        runtime.force_gc()?;
    }
    runtime.eval(SourceInput::from_javascript(
        "if(state.self!==state || state.item!==alias || state.other!==alias || Object.keys(state).join()!=='item,other,self') throw Error('lost record');state.item.value+=2;globalThis.answer=alias.value;"
    ))?;
    assert_eq!(
        runtime.context().global_object()?.get("answer")?,
        Some(G::Number(42.))
    );
    Ok(())
}

#[test]
fn globals_cross_process() -> Result<(), Box<dyn std::error::Error>> {
    const INPUT: &str = "OTTER_TEST_GLOBAL_GRAPH";
    let names = &["state", "alias", "token"];
    if let Some(path) = std::env::var_os(INPUT) {
        let mut rt = Runtime::builder().build_from_globals(names, &std::fs::read(path)?)?;
        assert!(rt.work_budget_stats().work_units_executed > 0);
        assert_eq!(rt.work_budget_stats().current_turn_work_units(), 0);
        rt.force_gc()?;
        rt.run_script(
            SourceInput::from_javascript(
                r#"
            if (state.self !== state || alias !== state.items || alias[0] !== state ||
                alias.length !== 6 || 1 in alias || !Object.is(alias[2], -0) ||
                !Number.isNaN(alias[3]) || alias[4] !== Infinity || alias[5] !== '🦦' ||
                Object.getPrototypeOf(state) !== Object.prototype ||
                state.__proto__ !== alias ||
                Object.getOwnPropertyDescriptor(state, '__proto__').writable ||
                Object.keys(globalThis).includes('token') || token !== 'ключ')
                throw Error('lost data');
        "#,
            ),
            "check.js",
        )?;
        return Ok(());
    }
    let mut rt = Runtime::new();
    rt.define_global("token", "ключ")?;
    rt.run_script(
        SourceInput::from_javascript(
            r#"
        globalThis.state = {items: []};
        state.self = state;
        globalThis.alias = state.items;
        Object.defineProperty(state, '__proto__', {value: alias});
        alias[0] = state;
        alias[2] = -0;
        alias[3] = NaN;
        alias[4] = Infinity;
        alias[5] = '🦦';
    "#,
        ),
        "seed.js",
    )?;
    let bytes = rt.context().global_object()?.snapshot(names)?;
    drop(rt);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("globals.bin");
    std::fs::write(&path, bytes)?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "globals_cross_process", "--nocapture"])
        .env(INPUT, path)
        .output()?;
    assert!(child.status.success(), "{child:?}");
    Ok(())
}

#[test]
fn snapshots_validate_before_publication() -> Result<(), OtterError> {
    use otter_runtime::embedding::{ResourceAccount, ResourceClass, ResourceLimits};
    let mut rt = Runtime::new();
    rt.run_script(
        SourceInput::from_javascript(
            r#"
        globalThis.count=0;
        globalThis.bad={get x(){count++; return 1}};
        globalThis.good={key: true};
        globalThis.Object=1;
    "#,
        ),
        "seed.js",
    )?;
    let global = rt.context().global_object()?;
    for name in ["bad", "missing", "Array"] {
        assert!(global.snapshot(&[name]).is_err());
    }
    assert_eq!(global.get("count")?, Some(G::Number(0.)));
    assert!(
        Runtime::builder()
            .build_from_globals(&["Object"], &global.snapshot(&["Object"])?)
            .is_err()
    );
    let names = &["good"];
    let mut bytes = global.snapshot(names)?;
    for end in 0..bytes.len() {
        assert!(
            Runtime::builder()
                .build_from_globals(names, &bytes[..end])
                .is_err()
        );
    }
    assert!(
        Runtime::builder()
            .build_from_globals(&["other"], &bytes)
            .is_err()
    );
    let class = ResourceClass::SnapshotRestoreBytes;
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(class, bytes.len() as u64)
            .build(),
    );
    let builder = || Runtime::builder().resource_account(account.clone());
    let other = account.reserve_exact(class, 1).unwrap();
    assert!(matches!(
        builder().build_from_globals(names, &bytes),
        Err(OtterError::Resource { .. })
    ));
    drop(other);
    builder().build_from_globals(names, &bytes)?;
    assert_eq!(account.snapshot().get(class).current(), 0);
    bytes.push(0);
    assert!(
        Runtime::builder()
            .build_from_globals(names, &bytes)
            .is_err()
    );
    Ok(())
}

#[test]
fn idle_images_refuse_atomic_waiters_without_consuming_them() -> Result<(), OtterError> {
    use otter_runtime::embedding::ConfigError;
    let source = || {
        SourceInput::from_javascript(
            "globalThis.done = false;
         globalThis.view = new Int32Array(new SharedArrayBuffer(4));
         Atomics.waitAsync(view, 0, 0).value.then(() => done = true);",
        )
    };
    let mut rt = Runtime::new();
    rt.run_script(source(), "park.js")?;
    let names = &["done"];
    assert!(rt.context().global_object()?.snapshot(names).is_err());
    rt.run_script(
        SourceInput::from_javascript("Atomics.notify(view, 0, 1)"),
        "wake.js",
    )?;
    assert!(rt.drive_pending_atomic_waits(std::time::Duration::ZERO)?);
    let bytes = rt.context().global_object()?.snapshot(names)?;
    let restored = Runtime::builder().build_from_globals(names, &bytes)?;
    assert_eq!(
        restored.context().global_object()?.get("done")?,
        Some(G::Boolean(true))
    );
    assert!(matches!(
        Runtime::builder().build_template(source(), "park.js"),
        Err(OtterError::Config {
            reason: ConfigError::PendingTemplateWork
        })
    ));
    Ok(())
}

#[test]
fn portable_work_remains_spent_across_restores() -> Result<(), OtterError> {
    use otter_runtime::embedding::{
        ResourceAccount, ResourceClass, ResourceLimits, WorkBudget,
        WorkBudgetExceededAction as Action,
    };
    let mut donor = Runtime::new();
    donor.run_script(
        SourceInput::from_javascript(
            "globalThis.count = 0; for (let i = 0; i < 500; i++) count++;",
        ),
        "work.js",
    )?;
    let spent = donor.work_budget_stats().work_units_executed;
    assert!(spent > 0);
    let names = &["count"];
    let bytes = donor.context().global_object()?.snapshot(names)?;
    let builder = |on_exceeded, limit| {
        Runtime::builder().work_budget(WorkBudget {
            max_total_work_units: Some(limit),
            on_exceeded,
            ..WorkBudget::default()
        })
    };
    for action in [Action::Reject, Action::Yield] {
        let account = ResourceAccount::new(ResourceLimits::builder().build());
        assert!(
            builder(action, spent - 1)
                .resource_account(account.clone())
                .build_from_globals(names, &bytes)
                .is_err()
        );
        let usage = account.snapshot();
        assert_eq!(usage.get(ResourceClass::Isolates).peak(), 0);
        assert_eq!(usage.get(ResourceClass::SnapshotRestoreBytes).current(), 0);
        let mut restored = builder(action, spent).build_from_globals(names, &bytes)?;
        let stats = restored.work_budget_stats();
        assert_eq!(stats.work_units_executed, spent);
        assert_eq!(stats.current_turn_work_units(), 0);
        let next = restored.run_script(SourceInput::from_javascript("count + 1"), "next.js");
        assert!(
            matches!(next, Err(OtterError::Runtime { diagnostic }) if diagnostic.code == "BUDGET_EXCEEDED")
        );
    }
    let mut observed = builder(Action::Observe, 1).build_from_globals(names, &bytes)?;
    observed.run_script(SourceInput::from_javascript("count++"), "next.js")?;
    let total = observed.work_budget_stats().work_units_executed;
    assert!(total > spent);
    let mut second = observed.context().global_object()?.snapshot(names)?;
    let restored = Runtime::builder().build_from_globals(names, &second)?;
    assert_eq!(restored.work_budget_stats().work_units_executed, total);
    second[..8].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(
        Runtime::builder()
            .build_from_globals(names, &second)
            .is_err()
    );
    Ok(())
}
