//! End-to-end coverage for the async native-method protocol.
//!
//! A `#[js_class]` method declared `async fn` compiles to the promise
//! protocol: sync prologue (brand snapshot + argument extraction),
//! a `Send` future on the shared Tokio runtime, and a completion job
//! that converts the result and settles on the isolate thread. The
//! event loop must stay alive while the future is outstanding (the
//! completer holds a liveness ref), immediately-ready futures must
//! settle with no executor round-trip, and rejections must surface as
//! real error instances.
//!
//! # Contents
//! - Immediate, suspended, rejected and abandoned async native methods.
//! - Runtime host-job structural/control/typed OOM and reaction-drain failures.
//!
//! # Invariants
//! - Futures carry owned Rust data and settle through the production job queue.
//! - Failed terminal credits leave no pending host activity or fabricated rejection.
//!
//! # See also
//! - `otter_vm::host_completion` and `otter_vm::marshal::PromiseCompleter`.

use otter_runtime::ValueWindow;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use otter_macros::{HostClass, js_class};
use otter_runtime::{
    ConsoleLevel, ConsoleSink, GlobalClass, HostCompletionAdmission, HostCompletionJob,
    HostCompletionOutcome, HostCompletionSink, NativeCtx, NativeError, Otter, OtterError, Runtime,
    SourceInput, Value,
};
use otter_vm::marshal::{IntoJs, JsError, MarshalCx};

#[path = "async_native_methods/error_boundary.rs"]
mod error_boundary;

#[derive(Debug, Default)]
struct LogCapture {
    events: Mutex<Vec<String>>,
}

impl LogCapture {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn snapshot(&self) -> Vec<String> {
        self.events.lock().expect("log mutex").clone()
    }
}

impl ConsoleSink for LogCapture {
    fn write(&self, level: ConsoleLevel, fields: &[String]) {
        if !matches!(level, ConsoleLevel::Log) {
            return;
        }
        self.events
            .lock()
            .expect("log mutex")
            .push(fields.join(" "));
    }
}

/// Test host class: real async work (Tokio sleep), an
/// immediately-ready async method, and an async rejection.
#[derive(Debug, Clone, HostClass)]
pub struct Sleeper {
    label: String,
}

#[js_class(name = "Sleeper", feature = WEB)]
impl Sleeper {
    #[constructor]
    fn js_new(label: otter_vm::marshal::USVString) -> Sleeper {
        Sleeper {
            label: label.into_string(),
        }
    }

    #[method(name = "wait")]
    async fn js_wait(self, ms: f64) -> String {
        tokio::time::sleep(std::time::Duration::from_millis(ms as u64)).await;
        format!("{}+{}", self.label, ms)
    }

    #[method(name = "quick")]
    async fn js_quick(self) -> f64 {
        // No await point: the glue's poll-once fast path settles this
        // without touching the executor.
        self.label.len() as f64
    }

    #[method(name = "boom")]
    async fn js_boom(self) -> Result<f64, JsError> {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        Err(JsError::Range(format!("{} exploded", self.label)))
    }

    #[method(name = "fatal")]
    async fn js_fatal(self, mode: f64) -> Result<f64, JsError> {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        let error = match mode as u32 {
            0 => NativeError::InvalidOperand,
            1 => NativeError::MissingReturn,
            2 => NativeError::Interrupted,
            3 => NativeError::BudgetExceeded {
                reason: "async budget detail".into(),
            },
            _ => NativeError::Exit { code: 27 },
        };
        Err(JsError::Native(error))
    }

    #[method(name = "conversionFailure")]
    async fn js_conversion_failure(self) -> StructuralConversionFailure {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        StructuralConversionFailure
    }

    #[method(name = "failSync")]
    fn js_fail_sync(&self) -> Result<f64, JsError> {
        Err(JsError::Native(NativeError::InvalidOperand))
    }

    #[method(name = "authoredError")]
    fn js_authored_error(&self, kind: f64) -> Result<f64, JsError> {
        let message = format!("{} exact text", self.label);
        Err(match kind as u32 {
            0 => JsError::Type(message),
            1 => JsError::Range(message),
            _ => JsError::Dom {
                name: "NotSupportedError",
                message,
            },
        })
    }

    #[method(name = "largeSync")]
    fn js_large_sync(&self) -> Result<f64, JsError> {
        Err(JsError::Native(NativeError::SyntaxError {
            name: "Sleeper.largeSync",
            reason: "m".repeat(8 * 1024 * 1024),
        }))
    }

    #[method(name = "syntax")]
    async fn js_syntax(self, large: bool) -> Result<f64, JsError> {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        Err(JsError::Native(NativeError::SyntaxError {
            name: "Sleeper.syntax",
            reason: if large {
                "m".repeat(8 * 1024 * 1024)
            } else {
                "original syntax payload".into()
            },
        }))
    }
}

/// A successful host result whose isolate-thread conversion fails structurally.
/// This has no GC data and must be projected by the same completion owner.
#[derive(Debug)]
pub struct StructuralConversionFailure;

impl IntoJs for StructuralConversionFailure {
    fn into_js<'s>(self, _cx: &mut MarshalCx<'_, '_, 's>) -> Result<otter_vm::Local<'s>, JsError> {
        Err(JsError::Native(NativeError::MissingReturn))
    }
}

static ADMISSION_PROBE_POLLED: AtomicBool = AtomicBool::new(false);
static HOSTLESS_FACTORY_CALLED: AtomicBool = AtomicBool::new(false);

fn hostless_factory_probe(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    ctx.scope(|scope| {
        let mut cx = MarshalCx::new(scope);
        let promise = cx
            .promise_from_future(|| {
                HOSTLESS_FACTORY_CALLED.store(true, Ordering::Release);
                std::future::pending::<Result<f64, JsError>>()
            })
            .map_err(|error| error.into_native("hostlessFactoryProbe"))?;
        Ok(cx.escape(promise))
    })
}

fn hostless_ready_probe(
    ctx: &mut NativeCtx<'_>,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    ctx.scope(|scope| {
        let mut cx = MarshalCx::new(scope);
        let promise = cx
            .promise_from_future(|| std::future::ready(Ok::<f64, JsError>(7.0)))
            .map_err(|error| error.into_native("hostlessReadyProbe"))?;
        Ok(cx.escape(promise))
    })
}

/// Host class whose async body records whether completion admission happened first.
#[derive(Debug, Clone, HostClass)]
pub struct AdmissionProbe {
    _marker: (),
}

#[js_class(name = "AdmissionProbe", feature = WEB)]
impl AdmissionProbe {
    #[constructor]
    fn js_new() -> AdmissionProbe {
        AdmissionProbe { _marker: () }
    }

    #[method(name = "start")]
    async fn js_start(self) -> f64 {
        ADMISSION_PROBE_POLLED.store(true, Ordering::Release);
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        1.0
    }
}

fn build_otter(capture: Arc<LogCapture>) -> Otter {
    Otter::builder()
        .console_sink(capture)
        .global_classes([GlobalClass::from_intrinsic::<SleeperIntrinsic>()])
        .build()
        .expect("otter")
}

struct ChannelCompletionSink {
    handle: tokio::runtime::Handle,
    tx: Sender<(
        HostCompletionAdmission,
        HostCompletionJob,
        HostCompletionOutcome,
    )>,
}

impl HostCompletionSink for ChannelCompletionSink {
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        self.handle.spawn(future);
    }

    fn complete(
        &self,
        admission: HostCompletionAdmission,
        job: HostCompletionJob,
        outcome: HostCompletionOutcome,
    ) -> Result<(), String> {
        self.tx
            .send((admission, job, outcome))
            .map_err(|_| "Layer A completion receiver closed".to_string())
    }

    fn finish_inline(
        &self,
        admission: HostCompletionAdmission,
        _outcome: HostCompletionOutcome,
    ) -> Result<(), String> {
        drop(admission);
        Ok(())
    }

    fn admit(&self) -> Result<HostCompletionAdmission, String> {
        Ok(HostCompletionAdmission::new(Box::new(())))
    }

    fn with_executor_context(&self, f: &mut dyn FnMut()) {
        let _guard = self.handle.enter();
        f();
    }
}

fn build_layer_a(
    capture: Arc<LogCapture>,
    handle: tokio::runtime::Handle,
) -> (
    Runtime,
    Receiver<(
        HostCompletionAdmission,
        HostCompletionJob,
        HostCompletionOutcome,
    )>,
) {
    let mut runtime = Runtime::builder()
        .console_sink(capture)
        .global_classes([GlobalClass::from_intrinsic::<SleeperIntrinsic>()])
        .build()
        .expect("runtime");
    let (tx, rx) = channel();
    runtime.install_host_completion_sink(Arc::new(ChannelCompletionSink { handle, tx }));
    (runtime, rx)
}

/// Real async: the future parks on Tokio, the event loop stays alive
/// until the completer settles, and the reaction sees the converted
/// Rust value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_method_settles_after_real_await() -> Result<(), OtterError> {
    let capture = LogCapture::new();
    let otter = build_otter(capture.clone());
    otter
        .handle()
        .run_script(
            SourceInput::from_javascript(
                r#"
                const s = new Sleeper("nap");
                const p = s.wait(20);
                if (typeof p.then !== "function") console.log("not-a-promise");
                p.then(
                    (v) => console.log("ok:" + v),
                    (e) => console.log("err:" + e),
                );
                "#,
            ),
            "<async-wait>",
        )
        .await?;
    assert_eq!(capture.snapshot(), vec!["ok:nap+20".to_string()]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_host_capacity_rejects_before_the_future_is_polled() -> Result<(), OtterError> {
    ADMISSION_PROBE_POLLED.store(false, Ordering::Release);
    let capture = LogCapture::new();
    let otter = Otter::builder()
        .completion_capacities(0, 0, 1)
        .console_sink(capture.clone())
        .global_classes([GlobalClass::from_intrinsic::<AdmissionProbeIntrinsic>()])
        .build()
        .expect("zero completion capacity is a valid fail-closed runtime");

    otter
        .handle()
        .run_script(
            SourceInput::from_javascript(
                r#"
                try {
                    new AdmissionProbe().start();
                    console.log("unexpected-success");
                } catch (error) {
                    console.log(error.name + ":" + /capacity/.test(error.message));
                }
                "#,
            ),
            "<async-admission-exhausted>",
        )
        .await?;

    assert!(!ADMISSION_PROBE_POLLED.load(Ordering::Acquire));
    assert_eq!(capture.snapshot(), vec!["TypeError:true".to_string()]);
    assert_eq!(otter.activity_stats().pending_ref_host_ops, 0);
    Ok(())
}

/// With no executor a future that would wait cannot be driven: the call
/// throws, and the future is dropped after its one poll.
#[test]
fn hostless_embedding_rejects_a_future_that_would_wait() {
    HOSTLESS_FACTORY_CALLED.store(false, Ordering::Release);
    let mut runtime = Runtime::builder().build().expect("hostless runtime");
    runtime
        .install_native_global("hostlessFactoryProbe", 0, hostless_factory_probe)
        .expect("probe installs");

    let result = runtime
        .eval(SourceInput::from_javascript(
            r#"
            let outcome;
            try {
                hostlessFactoryProbe();
                outcome = "unexpected-success";
            } catch (error) {
                outcome = error.name + ":" + /not available/.test(error.message);
            }
            outcome;
            "#,
        ))
        .expect("hostless admission failure is catchable");

    assert_eq!(result.completion_string(), "TypeError:true");
    assert!(HOSTLESS_FACTORY_CALLED.load(Ordering::Acquire));
}

/// With no executor a future that is ready at once still settles — the
/// data-only methods a browser embedding has (`Blob.text()`, a digest).
#[test]
fn hostless_embedding_settles_a_future_that_is_ready_at_once() {
    let mut runtime = Runtime::builder().build().expect("hostless runtime");
    runtime
        .install_native_global("hostlessReadyProbe", 0, hostless_ready_probe)
        .expect("probe installs");
    runtime
        .eval(SourceInput::from_javascript(
            "globalThis.out = 'pending'; hostlessReadyProbe().then(v => { out = 'ready:' + v; });",
        ))
        .expect("a ready future settles");
    let result = runtime
        .eval(SourceInput::from_javascript("out"))
        .expect("reads");
    assert_eq!(result.completion_string(), "ready:7");
}

/// Immediately-ready future: settles through the pre-settled promise
/// path (works even without the executor round-trip) and reactions
/// run on the ordinary microtask drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_method_fast_path_settles_ready_future() -> Result<(), OtterError> {
    let capture = LogCapture::new();
    let otter = build_otter(capture.clone());
    otter
        .handle()
        .run_script(
            SourceInput::from_javascript(
                r#"
                new Sleeper("abcd").quick().then((v) => console.log("quick:" + v));
                "#,
            ),
            "<async-quick>",
        )
        .await?;
    assert_eq!(capture.snapshot(), vec!["quick:4".to_string()]);
    let activity = otter.activity_stats();
    assert_eq!(activity.completed_host_ops, 1);
    assert_eq!(activity.cancelled_host_ops, 0);
    Ok(())
}

/// Async rejection surfaces as a real RangeError instance with the
/// body's message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_method_rejection_is_a_real_error_instance() -> Result<(), OtterError> {
    let capture = LogCapture::new();
    let otter = build_otter(capture.clone());
    otter
        .handle()
        .run_script(
            SourceInput::from_javascript(
                r#"
                new Sleeper("kaboom").boom().then(
                    (v) => console.log("ok:" + v),
                    (e) => console.log("rejected:" + (e instanceof RangeError) + ":" + e.message),
                );
                "#,
            ),
            "<async-boom>",
        )
        .await?;
    assert_eq!(
        capture.snapshot(),
        vec!["rejected:true:kaboom exploded".to_string()]
    );
    Ok(())
}

/// await inside an async function over an async native method — the
/// composed path (VM await machinery + host completion) end to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_method_composes_with_js_await() -> Result<(), OtterError> {
    let capture = LogCapture::new();
    let otter = build_otter(capture.clone());
    otter
        .handle()
        .run_script(
            SourceInput::from_javascript(
                r#"
                async function main() {
                    const a = await new Sleeper("a").wait(5);
                    const b = await new Sleeper("b").wait(1);
                    console.log("seq:" + a + "|" + b);
                }
                main();
                "#,
            ),
            "<async-compose>",
        )
        .await?;
    assert_eq!(capture.snapshot(), vec!["seq:a+5|b+1".to_string()]);
    Ok(())
}

#[test]
fn layer_a_embedder_delivers_async_completion_on_its_own_thread() {
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("Tokio runtime");
    let capture = LogCapture::new();
    let (mut runtime, completions) = build_layer_a(capture.clone(), executor.handle().clone());

    runtime
        .run_script(
            SourceInput::from_javascript(
                "new Sleeper('browser').wait(1).then(value => console.log(value));",
            ),
            "<layer-a-async>",
        )
        .expect("script starts async work");

    let (admission, job, outcome) = completions
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("executor posts the completion to the embedder queue");
    assert_eq!(outcome, HostCompletionOutcome::Completed);
    runtime
        .run_host_completion(job)
        .expect("live completion and its reaction drain succeed");
    drop(admission);

    assert_eq!(capture.snapshot(), vec!["browser+1".to_string()]);
}

#[test]
fn build_handle_uses_an_explicit_embedder_tokio_runtime() {
    let executor = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("Tokio runtime");
    let capture = LogCapture::new();
    let otter = Otter::builder()
        .tokio_handle(executor.handle().clone())
        .console_sink(capture.clone())
        .global_classes([GlobalClass::from_intrinsic::<SleeperIntrinsic>()])
        .build()
        .expect("otter");

    executor
        .block_on(otter.handle().run_script(
            SourceInput::from_javascript(
                "new Sleeper('shared').wait(1).then(value => console.log(value));",
            ),
            "<explicit-tokio>",
        ))
        .expect("script completes on the supplied executor");

    assert_eq!(capture.snapshot(), vec!["shared+1".to_string()]);
}

/// The same macro lowering supplies exact class/message payloads for ordinary
/// synchronous method errors; asynchronous rejection uses that owner too.
#[test]
fn synchronous_authored_error_messages_keep_their_original_text() {
    let capture = LogCapture::new();
    let otter = build_otter(capture.clone());
    otter.blocking_run_script(r#"
        for (let kind = 0; kind < 3; kind++) {
            try { new Sleeper('macro').authoredError(kind); }
            catch (error) {
                console.log((error instanceof RangeError ? 'RangeError' :
                    error instanceof TypeError ? 'TypeError' : 'wrong class') + ':' + error.message);
            }
        }
    "#).expect("actual macro method exceptions are caught");
    assert_eq!(
        capture.snapshot(),
        vec![
            "TypeError:macro exact text",
            "RangeError:macro exact text",
            "TypeError:NotSupportedError: macro exact text",
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordered_host_results_preserve_admission_order_and_inline_semantics()
-> Result<(), OtterError> {
    use otter_runtime::embedding::ResourceClass;
    let capture = LogCapture::new();
    let otter = Otter::builder()
        .ordered_host_completions(true)
        .console_sink(capture.clone())
        .global_classes([GlobalClass::from_intrinsic::<SleeperIntrinsic>()])
        .build()?;
    otter
        .handle()
        .run_script(
            SourceInput::from_javascript(
                r#"
        const s = new Sleeper("a");
        s.wait(60).then(x => console.log(x));
        s.quick().then(x => console.log("inline:" + x));
        s.boom().catch(e => console.log(e.name));
        s.wait(1).then(x => console.log(x));
    "#,
            ),
            "ordered.js",
        )
        .await?;
    assert_eq!(
        capture.snapshot(),
        ["inline:1", "a+60", "RangeError", "a+1"]
    );
    assert_eq!(otter.activity_stats().pending_ref_host_ops, 0);
    let usage = otter.resource_snapshot();
    for class in [ResourceClass::HostOperations, ResourceClass::QueuedTasks] {
        assert_eq!(usage.get(class).current(), 0);
    }
    otter.handle().shutdown_and_wait().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordered_callbacks_observe_the_same_clock_and_random_stream_across_runs()
-> Result<(), OtterError> {
    let mut observations = Vec::new();
    for (first, second) in [(40, 1), (1, 40), (10, 10)] {
        let capture = LogCapture::new();
        let otter = Otter::builder()
            .ordered_host_completions(true)
            .guest_time_millis(1234)
            .math_random_seed(17)
            .console_sink(capture.clone())
            .global_classes([GlobalClass::from_intrinsic::<SleeperIntrinsic>()])
            .build()?;
        otter
            .handle()
            .run_script(
                SourceInput::from_javascript(format!(
                    r#"
                const s = new Sleeper("test");
                function record(label) {{
                    console.log([label,Date.now(),Math.random()].join('|'));
                }}
                s.wait({first}).then(()=>record("first"));
                s.boom().catch(e=>record(e.name));
                s.wait({second}).then(()=>record("second"));
            "#
                )),
                "ordered-inputs.js",
            )
            .await?;
        let log = capture.snapshot();
        assert_eq!(log.len(), 3);
        for (entry, label) in log.iter().zip(["first", "RangeError", "second"]) {
            assert!(entry.starts_with(&format!("{label}|1234|")), "{log:?}");
        }
        observations.push(log);
        otter.handle().shutdown_and_wait().await;
    }
    assert!(
        observations.windows(2).all(|pair| pair[0] == pair[1]),
        "{observations:?}"
    );
    Ok(())
}
