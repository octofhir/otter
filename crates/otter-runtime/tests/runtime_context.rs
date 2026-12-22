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
fn globals_cross_process() -> Result<(), Box<dyn std::error::Error>> {
    const INPUT: &str = "OTTER_TEST_GLOBAL_GRAPH";
    let names = &["state", "alias", "token"];
    if let Some(path) = std::env::var_os(INPUT) {
        let mut rt = Runtime::builder().build_from_globals(names, &std::fs::read(path)?)?;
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
