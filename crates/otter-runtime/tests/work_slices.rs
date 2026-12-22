//! Managed work slices keep the command stack alive while the host decides.
//!
//! # Contents
//! Continuation, cancellation, timeouts and cumulative limits.
//!
//! # Invariants
//! No guest operation replays and a parked command never blocks Tokio.

use otter_runtime::JitSelection;
use otter_runtime::embedding::{
    ConfigError, Otter, OtterError, SourceInput, WorkBudget, WorkBudgetExceededAction,
    WorkSliceDecision,
};
use std::time::Duration;
use tokio::time::timeout;

fn budget() -> WorkBudget {
    WorkBudget {
        on_exceeded: WorkBudgetExceededAction::Yield,
        max_work_units_per_turn: Some(1024),
        ..WorkBudget::default()
    }
}

fn script() -> SourceInput {
    SourceInput::from_javascript(
        "globalThis.entries = (globalThis.entries || 0) + 1;
         let sum = 0; for (let i = 0; i < 20000; i++) sum += i;
         entries + ':' + sum;",
    )
}

#[tokio::test]
async fn resumes_same_stack_in_all_tiers() {
    for tier in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let otter = Otter::builder()
            .jit_compile_threads(0)
            .jit_selection(tier)
            .work_budget(budget())
            .build()
            .unwrap();
        let mut decisions = 0;
        let result = otter
            .handle()
            .run_script_with_yields(script(), "<resume>", |stats| {
                decisions += 1;
                assert_eq!(stats.forced_yields, decisions);
                assert_eq!(stats.turns_started, stats.turns_finished);
                assert_eq!(otter.budget_report().execution, stats);
                async {
                    tokio::task::yield_now().await;
                    WorkSliceDecision::Resume
                }
            })
            .await
            .unwrap();
        assert!(decisions > 1, "{tier:?}");
        assert_eq!(result.completion_string(), "1:199990000");
        assert_eq!(otter.budget_report().execution.forced_yields, decisions);
        otter.handle().shutdown_and_wait().await;
    }
}

#[tokio::test]
async fn stop_aborts_only_this_command() {
    let otter = Otter::builder().work_budget(budget()).build().unwrap();
    let error = otter
        .handle()
        .run_script_with_yields(script(), "<stop>", |_| async { WorkSliceDecision::Stop })
        .await
        .unwrap_err();
    assert!(matches!(error, OtterError::Interrupted), "{error:?}");
    let stats = otter.budget_report().execution;
    assert_eq!(stats.turns_finished, stats.turns_started);
    assert_eq!(stats.forced_yields, 1);
    assert_eq!(
        otter.eval("entries").await.unwrap().completion_string(),
        "1"
    );
    otter.handle().shutdown_and_wait().await;
}

#[tokio::test]
async fn total_limit_cannot_be_renewed_by_a_decision() {
    let otter = Otter::builder()
        .work_budget(WorkBudget {
            max_total_work_units: Some(2048),
            ..budget()
        })
        .jit_selection(JitSelection::InterpreterOnly)
        .build()
        .unwrap();
    let mut count = 0;
    let error = otter
        .handle()
        .run_script_with_yields(script(), "<limit>", |_| {
            count += 1;
            async { WorkSliceDecision::Resume }
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, OtterError::Runtime { diagnostic } if diagnostic.code == "BUDGET_EXCEEDED")
    );
    assert_eq!(count, 1);
    otter.handle().shutdown_and_wait().await;
}

#[tokio::test]
async fn dropping_pending_decision_releases_runner_and_next_command() {
    let otter = Otter::builder().work_budget(budget()).build().unwrap();
    let (paused, mut wait) = tokio::sync::mpsc::channel(1);
    let handle = otter.handle();
    {
        let task = handle.run_script_with_yields(script(), "<drop>", move |_| {
            paused.try_send(()).unwrap();
            std::future::pending()
        });
        tokio::pin!(task);
        tokio::select! {
            result = &mut task => panic!("unexpected completion {result:?}"),
            signal = wait.recv() => assert!(signal.is_some()),
        }
    }
    let result = timeout(Duration::from_secs(3), otter.eval("entries"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.completion_string(), "1");
    handle.shutdown_and_wait().await;
}

#[tokio::test]
async fn command_timeout_includes_a_pending_decision() {
    let otter = Otter::builder()
        .work_budget(budget())
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let mut paused = false;
    let error = otter
        .handle()
        .run_script_with_yields(script(), "<timeout>", |_| {
            paused = true;
            std::future::pending()
        })
        .await
        .unwrap_err();
    assert!(paused);
    assert!(matches!(error, OtterError::Timeout { .. }), "{error:?}");
    otter.handle().shutdown_and_wait().await;
}

#[tokio::test]
async fn missing_yield_limit_rejects_before_execution() {
    let otter = Otter::new();
    let error = otter
        .handle()
        .run_script_with_yields(script(), "<invalid>", |_| async {
            WorkSliceDecision::Resume
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        OtterError::Config {
            reason: ConfigError::MissingYieldLimit
        }
    ));
    assert_eq!(otter.budget_report().execution.turns_started, 0);
    otter.handle().shutdown_and_wait().await;
}

#[tokio::test]
async fn shutdown_interrupts_a_parked_runner_without_a_host_reply() {
    let otter = Otter::builder().work_budget(budget()).build().unwrap();
    let handle = otter.handle();
    let task = handle.run_script_with_yields(script(), "<shutdown>", |_| {
        handle.shutdown();
        std::future::pending()
    });
    let result = timeout(Duration::from_secs(3), task).await.unwrap();
    assert!(matches!(result, Err(OtterError::Interrupted)), "{result:?}");
    handle.shutdown_and_wait().await;
}

#[tokio::test]
async fn paused_script_keeps_priority_over_the_next_command() {
    let otter = Otter::builder().work_budget(budget()).build().unwrap();
    let handle = otter.handle();
    let (resume, mut admission) = tokio::sync::oneshot::channel();
    let mut first = Some(resume);
    let task = handle.run_script_with_yields(script(), "<priority>", |_| {
        let signal = first.take();
        async move {
            if let Some(signal) = signal {
                signal.send(()).unwrap();
                tokio::task::yield_now().await;
            }
            WorkSliceDecision::Resume
        }
    });
    tokio::pin!(task);
    tokio::select! {
        biased;
        result = &mut task => panic!("script finished before pause {result:?}"),
        _ = &mut admission => {}
    }
    let next = otter.eval("sum");
    tokio::pin!(next);
    tokio::select! {
        biased;
        result = &mut next => panic!("command overtook parked script {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    let (result, next) = tokio::join!(task, next);
    assert_eq!(result.unwrap().completion_string(), "1:199990000");
    assert_eq!(next.unwrap().completion_string(), "199990000");
    handle.shutdown_and_wait().await;
}

#[tokio::test]
async fn nested_exceptions_and_microtasks_preserve_host_effects_across_yields() {
    use otter_runtime::embedding::{ConsoleLevel, ConsoleSink};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default)]
    struct Log(Mutex<Vec<String>>);
    impl ConsoleSink for Log {
        fn write(&self, _: ConsoleLevel, fields: &[String]) {
            self.0.lock().unwrap().push(fields.join(" "));
        }
    }

    for tier in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let log = Arc::new(Log::default());
        let otter = Otter::builder()
            .console_sink(log.clone())
            .jit_compile_threads(0)
            .jit_selection(tier)
            .work_budget(budget())
            .build()
            .unwrap();
        let script = SourceInput::from_javascript(
            r#"
            function work(phase) {
                console.log(phase);
                let n = 0;
                for (let i = 0; i < 10000; ++i) n += i;
                return n;
            }
            function inner() {
                queueMicrotask(() => console.log(work("job")));
                throw work("inner");
            }
            function outer() {
                try { inner(); }
                catch (e) { return e + work("catch"); }
                finally { work("finally"); }
            }
            outer();
        "#,
        );
        let mut paused = [false; 4];
        let result = otter
            .handle()
            .run_script_with_yields(script, "<nested>", |_| {
                if let Some(phase @ 0..=3) = log.0.lock().unwrap().len().checked_sub(1) {
                    paused[phase] = true;
                }
                async { WorkSliceDecision::Resume }
            })
            .await
            .unwrap();
        assert_eq!(result.completion_string(), "99990000", "{tier:?}");
        assert_eq!(
            *log.0.lock().unwrap(),
            ["inner", "catch", "finally", "job", "49995000"],
            "{tier:?}"
        );
        assert_eq!(paused, [true; 4], "{tier:?}");
        otter.handle().shutdown_and_wait().await;
    }
}
