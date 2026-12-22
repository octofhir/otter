//! Host control of JavaScript time and pseudo-random input.
//!
//! # Contents
//! Date, Intl, Temporal, Math.random and direct timeout behavior.
//!
//! # Invariants
//! Controls belong to the isolate. Host deadlines remain independent.

use otter_runtime::JitSelection;
use otter_runtime::embedding::{OtterError, Runtime, SourceInput};
use std::time::Duration;

fn run(rt: &mut Runtime, text: &str) -> String {
    rt.eval(SourceInput::from_javascript(text))
        .unwrap()
        .completion_string()
        .to_owned()
}

#[test]
fn guest_clock_is_shared_by_date_temporal_and_intl() {
    let mut rt = Runtime::builder().build().unwrap();
    for ms in [0_i64, -1, 1_700_000_000_123] {
        rt.set_guest_time_millis(Some(ms)).unwrap();
        let observed = run(
            &mut rt,
            r#"
            (() => {
                const f=new Intl.DateTimeFormat('en-US',{timeZone:'UTC'});
                return [Date.now(), +new Date(), Temporal.Now.instant().epochMilliseconds,
                        Date()===new Date(Date.now()).toString(),
                        f.format()===f.format(Date.now()),
                        Temporal.Now.zonedDateTimeISO('UTC').epochMilliseconds].join('|');
            })()
        "#,
        );
        assert_eq!(observed, format!("{ms}|{ms}|{ms}|true|true|{ms}"));
    }
    rt.set_guest_time_millis(Some(-1)).unwrap();
    for ms in [i64::MIN, i64::MAX, 8_640_000_000_000_001] {
        assert!(rt.set_guest_time_millis(Some(ms)).is_err());
        assert_eq!(run(&mut rt, "Date.now()"), "-1");
    }
    rt.set_guest_time_millis(None).unwrap();
    assert_eq!(run(&mut rt, "Date.now()>0"), "true");
}

#[test]
fn seeded_sequences_survive_gc_and_match_across_tiers_and_isolates() {
    let mut reference = None;
    for tier in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let mut rt = Runtime::builder()
            .jit_selection(tier)
            .jit_compile_threads(0)
            .build()
            .unwrap();
        let mut peer = Runtime::builder().build().unwrap();
        let draw = "(() => { let r=Math.random, s=0; for(let i=0;i<2000;i++) s+=r(); return [s,Math.random()].join('|'); })()";
        rt.set_math_random_seed(Some(0));
        peer.set_math_random_seed(Some(0));
        let first = run(&mut rt, draw);
        assert_eq!(&first, reference.get_or_insert_with(|| first.clone()));
        rt.force_gc().expect("full collection");
        assert_eq!(run(&mut peer, draw), first);
        let second = run(&mut rt, draw);
        assert_ne!(second, first);
        assert_eq!(run(&mut peer, draw), second);
        rt.set_math_random_seed(Some(0));
        assert_eq!(run(&mut rt, draw), first);
        rt.set_math_random_seed(Some(u64::MAX));
        assert_ne!(run(&mut rt, draw), first);
    }
}

#[test]
fn frozen_guest_clock_does_not_freeze_host_deadlines() {
    let mut rt = Runtime::builder()
        .timeout(Duration::from_millis(100))
        .build()
        .unwrap();
    rt.set_guest_time_millis(Some(123)).unwrap();
    let result = rt.eval(SourceInput::from_javascript("while(Date.now()===123) {}"));
    assert!(matches!(result, Err(OtterError::Timeout { .. })));
    assert_eq!(run(&mut rt, "Date.now()"), "123");
}

#[tokio::test]
async fn templates_and_managed_runtimes_continue_the_captured_stream() {
    use otter_runtime::embedding::Otter;
    let donor = Runtime::builder()
        .math_random_seed(12)
        .guest_time_millis(9876);
    let mut oracle = donor.clone().build().unwrap();
    let setup = "globalThis.first = Math.random();";
    let query = "[Date.now(), first, Math.random()].join('|')";
    run(&mut oracle, setup);
    let expected = run(&mut oracle, query);
    let template = donor
        .build_template(SourceInput::from_javascript(setup), "init.js")
        .unwrap();
    let mut a = template.build().unwrap();
    let mut b = template.build().unwrap();
    assert_eq!(run(&mut a, query), expected);
    assert_eq!(run(&mut b, query), expected);
    let engine = Otter::builder()
        .math_random_seed(12)
        .guest_time_millis(9876)
        .build()
        .unwrap();
    engine.eval(setup).await.unwrap();
    assert_eq!(
        engine.eval(query).await.unwrap().completion_string(),
        expected
    );
    engine.handle().shutdown_and_wait().await;
}

#[test]
fn invalid_builder_time_is_rejected() {
    assert!(matches!(
        Runtime::builder().guest_time_millis(i64::MAX).build(),
        Err(OtterError::Usage { .. })
    ));
}
