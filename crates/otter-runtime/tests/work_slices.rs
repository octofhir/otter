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

#[tokio::test(flavor = "current_thread")]
async fn direct_isolates_interleave_on_one_thread_and_keep_nested_state() {
    use otter_runtime::embedding::{ResourceAccount, ResourceClass, Runtime};
    let thread = std::thread::current().id();
    for tier in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let account = ResourceAccount::default();
        let make = || {
            Box::new(
                Runtime::builder()
                    .resource_account(account.clone())
                    .jit_selection(tier)
                    .jit_compile_threads(0)
                    .work_budget(budget())
                    .build()
                    .unwrap(),
            )
        };
        let mut a = make();
        let b = make();
        a.eval(SourceInput::from_javascript("1")).unwrap();
        let source = SourceInput::from_javascript(
            r#"
            var events = [];
            function work(label) {
                events.push(label);
                let sum = 0;
                for (let i = 0; i < 12000; ++i) sum += i;
                return sum;
            }
            function inner() {
                queueMicrotask(() => work("job"));
                throw work("throw");
            }
            function outer() {
                try { inner(); }
                catch (e) { return e + work("catch"); }
                finally { work("finally"); }
            }
            outer();
        "#,
        );
        let mut visits = 0;
        let long = a.run_script_with_yields(source, "long.js", |_| {
            assert_eq!(thread, std::thread::current().id());
            visits += 1;
            async { WorkSliceDecision::Resume }
        });
        let short = b.run_script_with_yields(script(), "short.js", |_| {
            assert_eq!(thread, std::thread::current().id());
            async { WorkSliceDecision::Resume }
        });
        let ((mut a, x), (_, y)) = tokio::join!(long, short);
        assert!(visits > 1);
        assert_eq!(x.unwrap().completion_string(), "143988000");
        assert_eq!(y.unwrap().completion_string(), "1:199990000");
        let snapshot = account.snapshot();
        let usage = snapshot.get(ResourceClass::WorkerStackBytes);
        assert_eq!(usage.current(), 0);
        assert_eq!(
            usage.peak(),
            2 * otter_runtime::RUNTIME_THREAD_STACK_BYTES as u64
        );
        a.force_gc().expect("full collection");
        assert_eq!(
            a.eval(SourceInput::from_javascript("events.join(',')"))
                .unwrap()
                .completion_string(),
            "throw,catch,finally,job"
        );
    }
}

#[tokio::test]
async fn direct_stop_returns_isolate_and_drop_cancels_suspended_execution() {
    use otter_runtime::embedding::{ResourceClass, Runtime};
    let runtime = Box::new(Runtime::builder().work_budget(budget()).build().unwrap());
    let account = runtime.resource_account();
    let (mut runtime, result) = runtime
        .run_script_with_yields(script(), "stop.js", |_| async { WorkSliceDecision::Stop })
        .await;
    assert!(matches!(result, Err(OtterError::Interrupted)));
    assert_eq!(
        runtime
            .eval(SourceInput::from_javascript("entries"))
            .unwrap()
            .completion_string(),
        "1"
    );
    {
        let run = runtime.run_script_with_yields(
            SourceInput::from_javascript("while (true) {}"),
            "cancel.js",
            |_| std::future::pending(),
        );
        tokio::pin!(run);
        tokio::select! {
            biased;
            _ = &mut run => panic!("completed while suspended"),
            () = tokio::task::yield_now() => {}
        }
        assert!(
            account
                .snapshot()
                .get(ResourceClass::WorkerStackBytes)
                .current()
                > 0
        );
    }
    for class in [ResourceClass::Isolates, ResourceClass::WorkerStackBytes] {
        assert_eq!(account.snapshot().get(class).current(), 0);
    }
}

#[tokio::test]
async fn direct_stack_limit_rejects_before_script_effects() {
    use otter_runtime::embedding::{ResourceAccount, ResourceClass, ResourceLimits, Runtime};
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(
                ResourceClass::WorkerStackBytes,
                otter_runtime::RUNTIME_THREAD_STACK_BYTES as u64 - 1,
            )
            .build(),
    );
    let rt = Box::new(
        Runtime::builder()
            .resource_account(account)
            .work_budget(budget())
            .build()
            .unwrap(),
    );
    let (mut rt, result) = rt
        .run_script_with_yields(script(), "denied.js", |_| async {
            WorkSliceDecision::Resume
        })
        .await;
    assert!(matches!(result, Err(OtterError::Resource { .. })));
    assert_eq!(
        rt.eval(SourceInput::from_javascript("typeof entries"))
            .unwrap()
            .completion_string(),
        "undefined"
    );
    rt.run_script_deferred(
        SourceInput::from_javascript("globalThis.done=0;queueMicrotask(()=>done++)"),
        "queued.js",
    )
    .unwrap();
    let (mut rt, denied) = rt
        .run_one_microtask_with_yields(|_| async { WorkSliceDecision::Resume })
        .await;
    assert!(matches!(denied, Err(OtterError::Resource { .. })));
    assert!(rt.run_one_microtask().unwrap());
    assert!(!rt.run_one_microtask().unwrap());
    assert_eq!(
        rt.eval(SourceInput::from_javascript("done"))
            .unwrap()
            .completion_string(),
        "1"
    );
}

#[tokio::test]
async fn direct_timeout_wakes_pending_decision_and_returns_runtime() {
    use otter_runtime::embedding::Runtime;
    let rt = Box::new(
        Runtime::builder()
            .work_budget(budget())
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap(),
    );
    let mut paused = false;
    let (mut rt, outcome) = timeout(
        Duration::from_secs(5),
        rt.run_script_with_yields(script(), "timeout.js", |_| {
            paused = true;
            std::future::pending()
        }),
    )
    .await
    .unwrap();
    assert!(paused);
    assert!(
        matches!(outcome, Err(OtterError::Timeout { .. })),
        "{outcome:?}"
    );
    assert_eq!(
        rt.eval(SourceInput::from_javascript("entries"))
            .unwrap()
            .completion_string(),
        "1"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn direct_pending_decision_allows_peer_to_finish_and_interrupt_it() {
    use otter_runtime::embedding::Runtime;

    let rt = Box::new(Runtime::builder().work_budget(budget()).build().unwrap());
    let interrupt = rt.interrupt_handle();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut started = Some(tx);
    let waiting = rt.run_script_with_yields(script(), "wait.js", |_| {
        started.take().unwrap().send(()).unwrap();
        std::future::pending()
    });
    let peer = async move {
        rx.await.unwrap();
        let mut peer = Runtime::builder().build().unwrap();
        let response = peer.eval(SourceInput::from_javascript("6 * 7")).unwrap();
        assert_eq!(response.completion_string(), "42");
        interrupt.interrupt();
    };
    let ((_, outcome), ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(waiting, peer)
    })
    .await
    .unwrap();
    assert!(matches!(outcome, Err(OtterError::Interrupted)));
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test]
async fn direct_optimized_loop_resumes_after_tier_up() {
    use otter_runtime::embedding::Runtime;
    let rt = Box::new(
        Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(JitSelection::ProductionTiered)
            .work_budget(budget())
            .build()
            .unwrap(),
    );
    let source = SourceInput::from_javascript(
        "function sum(n) { let x = 0; for(let i=0;i<n;i++) x=(x+i)|0; return x; }
         let answer=0; for(let i=0;i<100;i++) answer+=sum(10000); answer;",
    );
    let mut pauses = 0;
    let (mut rt, result) = rt
        .run_script_with_yields(source, "hot.js", |_| {
            pauses += 1;
            async { WorkSliceDecision::Resume }
        })
        .await;
    assert_eq!(result.unwrap().completion_string(), "4999500000");
    let stats = rt.execution_stats();
    assert!(
        stats.jit_optimized_entries
            + stats.jit_optimized_osr_entries
            + stats.jit_generated_optimizing_entries
            > 0,
        "{stats:?}"
    );
    assert!(pauses > 10);
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test(flavor = "current_thread")]
async fn optimized_osr_yields_reconstruct_the_active_loop_before_resuming() {
    use otter_runtime::embedding::Runtime;
    let rt = Box::new(
        Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(JitSelection::ProductionTiered)
            .work_budget(budget())
            .build()
            .unwrap(),
    );
    let mut pauses = 0;
    let (mut rt, result) = rt
        .run_script_with_yields(
            SourceInput::from_javascript(
                r#"
        function run(n) {
            let total = 0;
            const original = { n: 7 };
            let current = original;
            for (let i=0; i<n; i++) {
                total = (total + (i & original.n)) | 0;
                if ((i & 2047) === 0) current = { source: original, i: i };
            }
            if (current.source !== original || current.i !== n - 2048) throw 1;
            return total;
        }
        run(262144)
    "#,
            ),
            "osr-yield.js",
            |stats| {
                pauses += 1;
                assert_eq!(stats.forced_yields, pauses);
                async { WorkSliceDecision::Resume }
            },
        )
        .await;
    assert_eq!(result.unwrap().completion_string(), "917504");
    let stats = rt.execution_stats();
    assert!(stats.jit_optimized_osr_yields > 1, "{stats:?}");
    assert!(stats.jit_optimized_osr_entries >= stats.jit_optimized_osr_yields);
    assert!(pauses >= stats.jit_optimized_osr_yields);
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test(flavor = "current_thread")]
async fn stop_at_reconstructed_loop_skips_guest_cleanup_and_releases_the_stack() {
    use otter_runtime::embedding::{ResourceClass, Runtime};
    let rt = Box::new(
        Runtime::builder()
            .jit_compile_threads(0)
            .jit_selection(JitSelection::ProductionTiered)
            .work_budget(budget())
            .build()
            .unwrap(),
    );
    let (mut rt, result) = rt
        .run_script_with_yields(
            SourceInput::from_javascript(
                r#"
        var starts=0, effects=0;
        function spin(n) {
            starts++;
            let total=0;
            for (let i=0; i<n; i++) total = (total + (i & 7)) | 0;
            effects++;
            return total;
        }
        try { spin(262144); } catch(e) { effects++; } finally { effects++; }
    "#,
            ),
            "stop-osr.js",
            |stats| async move {
                if stats.optimized_osr_yields == 1 {
                    WorkSliceDecision::Stop
                } else {
                    WorkSliceDecision::Resume
                }
            },
        )
        .await;
    assert!(matches!(result, Err(OtterError::Interrupted)), "{result:?}");
    let stats = rt.work_budget_stats();
    assert_eq!(stats.optimized_osr_yields, 1);
    assert_eq!(stats.turns_started, stats.turns_finished);
    assert_eq!(
        rt.resource_account()
            .snapshot()
            .get(ResourceClass::WorkerStackBytes)
            .current(),
        0
    );
    rt.force_gc().expect("full collection");
    assert_eq!(
        rt.eval(SourceInput::from_javascript(
            "[starts,effects,spin(8)].join(',')"
        ))
        .unwrap()
        .completion_string(),
        "1,0,28"
    );
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test(flavor = "current_thread")]
async fn yielded_optimized_loop_preserves_live_aliases_like_interpreter() {
    use otter_runtime::embedding::Runtime;
    let mut oracle = None;
    for tier in [
        JitSelection::InterpreterOnly,
        JitSelection::ProductionTiered,
    ] {
        let rt = Box::new(
            Runtime::builder()
                .jit_compile_threads(0)
                .jit_selection(tier)
                .work_budget(budget())
                .build()
                .unwrap(),
        );
        let source = SourceInput::from_javascript(
            r#"
            let entries=0, exits=0;
            function work(box) {
                let saved=box.item;
                entries++;
                try {
                    for(let i=0;i<2048;i++) {
                        if ((i & 511) === 0) box.item = {next:saved, n:i};
                        saved.n = (saved.n + i) | 0;
                    }
                    if (box.item.next !== saved) throw 1;
                    return saved.n;
                } finally { exits++; }
            }
            let total=0;
            for(let i=0;i<64;i++) total+=work({item:{n:i}});
            [entries, exits, total].join(',');
        "#,
        );
        let mut pauses = 0;
        let (mut rt, result) = rt
            .run_script_with_yields(source, "alias.js", |_| {
                pauses += 1;
                async { WorkSliceDecision::Resume }
            })
            .await;
        assert!(pauses > 10);
        let value = result.unwrap().completion_string().to_owned();
        if let Some(expected) = &oracle {
            let stats = rt.execution_stats();
            assert!(
                stats.jit_optimized_entries
                    + stats.jit_optimized_osr_entries
                    + stats.jit_generated_optimizing_entries
                    > 0,
                "{stats:?}"
            );
            assert_eq!(&value, expected);
        } else {
            assert_eq!(value, format!("64,64,{}", 64 * 2047 * 1024 + 63 * 32));
            oracle = Some(value);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn yields_preserve_stack_depth_and_unwind_each_frame_once() {
    use otter_runtime::embedding::{ResourceClass, Runtime};
    for tier in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let runtime = Box::new(
            Runtime::builder()
                .jit_selection(tier)
                .jit_compile_threads(0)
                .max_stack_depth(32)
                .work_budget(budget())
                .build()
                .unwrap(),
        );
        let source = SourceInput::from_javascript(
            r#"
            var entries=0, exits=0, caught=false, jobs=0;
            function descend(n) {
                entries++;
                try {
                    let sum=0;
                    for(let i=0;i<128;i++) sum+=i;
                    if(n>0) return descend(n-1)+1;
                    return 0;
                } finally { exits++; }
            }
            try { descend(100); } catch(e) { caught=e instanceof RangeError; }
            queueMicrotask(()=>{jobs++});
            [entries,exits,caught].join(',');
        "#,
        );
        let mut pauses = 0;
        let (mut runtime, result) = runtime
            .run_script_with_yields(source, "depth.js", |_| {
                pauses += 1;
                async { WorkSliceDecision::Resume }
            })
            .await;
        assert!(pauses > 1, "{tier:?}");
        assert_eq!(
            result.unwrap().completion_string(),
            "31,31,true",
            "{tier:?}"
        );
        assert_eq!(
            runtime
                .resource_account()
                .snapshot()
                .get(ResourceClass::WorkerStackBytes)
                .current(),
            0
        );
        runtime.force_gc().expect("full collection");
        assert_eq!(
            runtime
                .eval(SourceInput::from_javascript("jobs+41"))
                .unwrap()
                .completion_string(),
            "42"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn short_isolate_finishes_while_a_peer_yields_and_another_waits_for_io() {
    use otter_runtime::embedding::{ResourceAccount, ResourceClass, Runtime};
    use std::cell::Cell;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let account = ResourceAccount::default();
    let make = || {
        Box::new(
            Runtime::builder()
                .resource_account(account.clone())
                .work_budget(budget())
                .build()
                .unwrap(),
        )
    };
    let (mut tx, rx) = tokio::io::duplex(1);
    let mut input = Some(rx);
    let waiting = make().run_script_with_yields(script(), "waiting.js", move |_| {
        let reader = input.take();
        async move {
            if let Some(mut reader) = reader {
                assert_eq!(reader.read_u8().await.unwrap(), 42);
            }
            WorkSliceDecision::Resume
        }
    });
    let visits = Cell::new(0);
    let long = make().run_script_with_yields(script(), "long.js", |_| {
        visits.set(visits.get() + 1);
        async { WorkSliceDecision::Resume }
    });
    let quick = async {
        // Poll both long commands first. Even an immediately ready Resume
        // must hand control back to this executor before the next slice.
        assert_eq!(visits.get(), 1);
        let mut peer = make();
        let answer = peer.eval(SourceInput::from_javascript("6*7")).unwrap();
        assert_eq!(answer.completion_string(), "42");
        assert_eq!(
            account
                .snapshot()
                .get(ResourceClass::WorkerStackBytes)
                .current(),
            2 * otter_runtime::RUNTIME_THREAD_STACK_BYTES as u64
        );
        tx.write_u8(42).await.unwrap();
    };
    let ((_, first), (_, second), ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(biased; waiting,long,quick)
    })
    .await
    .unwrap();
    assert!(visits.get() > 1);
    for result in [first, second] {
        assert_eq!(result.unwrap().completion_string(), "1:199990000");
    }
    assert_eq!(
        account
            .snapshot()
            .get(ResourceClass::WorkerStackBytes)
            .current(),
        0
    );
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test(flavor = "current_thread")]
async fn warmed_function_reconstructs_before_pause_without_replaying_caller() {
    use otter_runtime::embedding::{ResourceClass, Runtime};
    for stop in [false, true] {
        let mut rt = Box::new(
            Runtime::builder()
                .jit_compile_threads(0)
                .jit_selection(JitSelection::ProductionTiered)
                .work_budget(budget())
                .build()
                .unwrap(),
        );
        // Warm without a host gate so the first reconstructed pause belongs
        // to the measured invocation, regardless of tier-up timing.
        rt.eval(SourceInput::from_javascript(
            r#"
            var starts=0, finishes=0, cleanups=0;
            function sum(n, box) {
                starts++;
                let total=0;
                for(let j=0;j<n;j++) total=(total+(j&7))|0;
                finishes++;
                return total+box.n;
            }
            function outer(n, box) {
                const saved=box;
                const value=sum(n,box);
                if (box!==saved) throw 1;
                return value+saved.n;
            }
            const arg={n:7};
            for(let i=0;i<2000;i++) outer(32,arg);
            starts=0;finishes=0;
        "#,
        ))
        .unwrap();
        let before = rt.execution_stats();
        let (mut rt, result) = rt
            .run_script_with_yields(
                SourceInput::from_javascript(
                    r#"
            var answer=0;
            try { answer=outer(262144,arg); } finally { cleanups++; }
            answer
        "#,
                ),
                "warm-entry.js",
                |stats| async move {
                    if stop && stats.optimized_entry_yields > 0 {
                        WorkSliceDecision::Stop
                    } else {
                        WorkSliceDecision::Resume
                    }
                },
            )
            .await;
        let stats = rt.execution_stats();
        assert!(stats.jit_optimized_entry_yields > 0, "{stats:?} {result:?}");
        assert_eq!(
            stats.jit_optimized_deopts, before.jit_optimized_deopts,
            "{stats:?}"
        );
        assert_eq!(
            stats.jit_generated_optimizing_deopts,
            before.jit_generated_optimizing_deopts
        );
        if stop {
            assert!(matches!(result, Err(OtterError::Interrupted)), "{result:?}");
        } else {
            assert_eq!(result.unwrap().completion_string(), "917518");
        }
        assert_eq!(
            rt.resource_account()
                .snapshot()
                .get(ResourceClass::WorkerStackBytes)
                .current(),
            0
        );
        rt.force_gc().expect("full collection");
        assert_eq!(
            rt.eval(SourceInput::from_javascript(
                "[starts,finishes,cleanups,sum(8,arg)].join(',')"
            ))
            .unwrap()
            .completion_string(),
            if stop { "1,0,0,35" } else { "1,1,1,35" }
        );
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[tokio::test(flavor = "current_thread")]
async fn inline_loop_pause_restores_caller_and_callee_before_host_decision() {
    use otter_runtime::embedding::{ResourceClass, Runtime};
    for stop in [false, true] {
        let mut rt = Box::new(
            Runtime::builder()
                .jit_compile_threads(0)
                .jit_selection(JitSelection::ProductionTiered)
                .work_budget(budget())
                .build()
                .unwrap(),
        );
        const SETUP: &str = r#"
            "use strict"; let starts=0,ends=0;
            function leaf(n){let s=0;for(let i=0;i<n;i++)s=(s+(i&7))|0;return s}
            function parent(n,box){
                let s=0;
                for(let i=0;i<n;i++){
                    starts++;
                    const v=leaf(32);
                    ends++;
                    s=(s+v)|0;
                }
                return s+box.x
            }
            const box={x:7};
        "#;
        const JOB: &str = r#"
            "use strict";
            function* job(){const saved=parent(4096,box);const delta=yield saved;return saved+delta}
            function* wrapper(){return yield* job()}
        "#;
        const RUN: &str = "globalThis.it=wrapper();it.next().value";
        rt.eval(SourceInput::from_javascript(SETUP)).unwrap();
        rt.eval(SourceInput::from_javascript(JOB)).unwrap();
        rt.eval(SourceInput::from_javascript(
            r#"
            // Fund the inline body on the compact OSR generation first.
            for(let i=0;i<4096;i++)leaf(8);
            parent(8,box);
            parent(32000,box);
            starts=0;ends=0;
        "#,
        ))
        .unwrap();
        let before = rt.execution_stats();
        let (mut rt, result) = rt
            .run_script_with_yields(
                SourceInput::from_javascript(if stop { "parent(4096,box)" } else { RUN }),
                "inline-pause.js",
                |stats| async move {
                    if stop && stats.optimized_inline_yields > 0 {
                        WorkSliceDecision::Stop
                    } else {
                        WorkSliceDecision::Resume
                    }
                },
            )
            .await;
        let stats = rt.execution_stats();
        assert!(
            stats.jit_optimized_inline_yields > 0,
            "{stats:?} {result:?}"
        );
        assert_eq!(stats.jit_optimized_deopts, before.jit_optimized_deopts);
        assert_eq!(
            stats.jit_generated_optimizing_deopts,
            before.jit_generated_optimizing_deopts
        );
        if stop {
            assert!(matches!(result, Err(OtterError::Interrupted)), "{result:?}");
        } else {
            let mut oracle = Runtime::builder()
                .jit_selection(JitSelection::InterpreterOnly)
                .build()
                .unwrap();
            oracle.eval(SourceInput::from_javascript(SETUP)).unwrap();
            oracle.eval(SourceInput::from_javascript(JOB)).unwrap();
            let expected = oracle.eval(SourceInput::from_javascript(RUN)).unwrap();
            assert_eq!(
                result.unwrap().completion_string(),
                expected.completion_string()
            );
            assert_eq!(expected.completion_string(), "458759");
            const ROOTS: &[&str] = &["it"];
            const OWNERS: &[&str] = &["wrapper", "job"];
            let spent = rt.work_budget_stats().work_units_executed;
            let bytes = rt
                .context()
                .global_object()
                .unwrap()
                .snapshot_with_generators(ROOTS, OWNERS)
                .unwrap();
            // The receiver has neither parent nor leaf. Prefix replay would fail.
            let actual = std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn(move || {
                    let template = Runtime::builder()
                        .jit_selection(JitSelection::InterpreterOnly)
                        .build_template(SourceInput::from_javascript(JOB), "receiver.js")
                        .unwrap();
                    let mut worker = template
                        .build_from_generator_checkpoint(ROOTS, OWNERS, &bytes)
                        .unwrap();
                    assert_eq!(worker.work_budget_stats().work_units_executed, spent);
                    worker.force_gc().unwrap();
                    worker
                        .eval(SourceInput::from_javascript("it.next(1).value"))
                        .unwrap()
                        .completion_string()
                        .to_owned()
                })
                .unwrap()
                .join()
                .unwrap();
            assert_eq!(
                actual,
                oracle
                    .eval(SourceInput::from_javascript("it.next(1).value"))
                    .unwrap()
                    .completion_string()
            );
        }
        assert_eq!(
            rt.resource_account()
                .snapshot()
                .get(ResourceClass::WorkerStackBytes)
                .current(),
            0
        );
        rt.force_gc().expect("full collection");
        assert_eq!(
            rt.eval(SourceInput::from_javascript(
                "[starts-ends,ends===4096,parent(1,box)].join(',')"
            ))
            .unwrap()
            .completion_string(),
            if stop { "1,false,119" } else { "0,true,119" }
        );
    }
}
