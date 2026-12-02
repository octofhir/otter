//! Native binding for the streamed `node:http2` surface.
//!
//! # Contents
//! - Installs the private CommonJS binding and validates handle operations.
//! - Projects protocol events onto the isolate through a rooted dispatcher.
//! - Delegates session and byte transport to `transport`.
//!
//! # Invariants
//! - The listen and dial boundaries check the network grant before opening I/O.
//! - Host tasks carry owned headers, admitted bytes and opaque integer IDs.
//! - JavaScript handles are created only in an isolate-side native scope.
//!
//! # See also
//! - `http2.js` owns the Node-facing streams and events.
//! - `transport_payload` owns the runtime and binding byte budgets.

mod tls;
mod transport;

use std::sync::{Arc, OnceLock};

use otter_runtime::{
    CapabilitySet, OtterError, Runtime, RuntimeLiveness, RuntimeLocal, RuntimeNativeCtx as Ctx,
    RuntimeNativeError as Error, RuntimeNativeScope, RuntimePersistentRootId, RuntimeTask,
    RuntimeTaskSpawner, RuntimeValue as Value, runtime_arg_to_string, runtime_type_error,
};
use otter_vm::ValueWindow;

use crate::transport_payload::QueuedPayload;
use transport::{PairList, State, Write};

#[derive(Clone)]
struct Binding {
    capabilities: CapabilitySet,
    spawner: Option<RuntimeTaskSpawner>,
    state: Arc<BindingState>,
    dispatch: Arc<OnceLock<RuntimePersistentRootId>>,
}

struct BindingState(Arc<State>);

impl std::ops::Deref for BindingState {
    type Target = Arc<State>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for BindingState {
    fn drop(&mut self) {
        self.0.close_all();
    }
}

#[derive(Clone)]
struct Route {
    spawner: RuntimeTaskSpawner,
    dispatch: RuntimePersistentRootId,
}

enum Payload {
    None,
    Number(u32),
    Text(String),
    Headers(PairList),
    Incoming {
        session: u32,
        stream: u32,
        wire: u32,
        end: bool,
        headers: PairList,
    },
    Bytes(QueuedPayload),
}

struct Event {
    dispatch: RuntimePersistentRootId,
    kind: &'static str,
    id: u32,
    payload: Payload,
}

impl Route {
    async fn emit(&self, kind: &'static str, id: u32, payload: Payload) -> bool {
        self.spawner
            .enqueue_ordered(
                Event {
                    dispatch: self.dispatch,
                    kind,
                    id,
                    payload,
                },
                RuntimeLiveness::Ref,
            )
            .await
    }
}

impl RuntimeTask for Event {
    fn run(self: Box<Self>, runtime: &mut Runtime) -> Result<(), OtterError> {
        let Some(context) = runtime.realm_execution_context() else {
            return Ok(());
        };
        runtime.run_native_event(&context, |ctx| {
            let Some(dispatch) = ctx.persistent_root_get(self.dispatch) else {
                return Ok(Value::undefined());
            };
            ctx.scope(|mut scope| {
                let dispatch = scope.value(dispatch);
                let kind = scope.string(self.kind)?;
                let id = scope.number(f64::from(self.id));
                let mut extra = scope.undefined();
                let payload = match self.payload {
                    Payload::None => scope.undefined(),
                    Payload::Number(value) => scope.number(f64::from(value)),
                    Payload::Text(value) => scope.string(&value)?,
                    Payload::Headers(pairs) => header_array(&mut scope, pairs)?,
                    Payload::Incoming {
                        session,
                        stream,
                        wire,
                        end,
                        headers,
                    } => {
                        extra = scope.number(f64::from(session));
                        let pairs = header_array(&mut scope, headers)?;
                        let incoming = scope.array(4)?;
                        let stream = scope.number(f64::from(stream));
                        let wire = scope.number(f64::from(wire));
                        let end = scope.boolean(end);
                        scope.set_index(incoming, 0, stream)?;
                        scope.set_index(incoming, 1, pairs)?;
                        scope.set_index(incoming, 2, wire)?;
                        scope.set_index(incoming, 3, end)?;
                        incoming
                    }
                    Payload::Bytes(bytes) => {
                        let (bytes, lease) = bytes.into_parts();
                        let data = scope.array_buffer_from_bytes(bytes)?;
                        drop(lease);
                        data
                    }
                };
                let undefined = scope.undefined();
                let result = scope.call(dispatch, undefined, &[kind, id, payload, extra])?;
                Ok(scope.finish(result))
            })
        })?;
        Ok(())
    }
}

fn header_array<'scope>(
    scope: &mut RuntimeNativeScope<'scope, '_>,
    pairs: PairList,
) -> Result<RuntimeLocal<'scope>, Error> {
    let array = scope.array(pairs.len() * 2)?;
    for (index, (name, value)) in pairs.into_iter().enumerate() {
        let name = scope.string(&name)?;
        let value = scope.string(&value)?;
        scope.set_index(array, index * 2, name)?;
        scope.set_index(array, index * 2 + 1, value)?;
    }
    Ok(array)
}

type Call = fn(&Binding, &mut Ctx<'_>, ValueWindow<'_>) -> Result<Value, Error>;
const METHODS: &[(&str, u8, Call)] = &[
    ("dispatch", 1, Binding::dispatch),
    ("listen", 4, Binding::listen),
    ("connect", 4, Binding::connect),
    ("request", 3, Binding::request),
    ("respond", 4, Binding::respond),
    ("read", 1, Binding::read),
    ("write", 2, Binding::write),
    ("end", 1, Binding::end),
    ("reset", 2, Binding::reset),
    ("close", 1, Binding::close),
    ("hold", 2, Binding::hold),
];

pub(super) fn install<'scope>(
    scope: &mut RuntimeNativeScope<'scope, '_>,
    capabilities: &CapabilitySet,
    spawner: Option<RuntimeTaskSpawner>,
    _module: RuntimeLocal<'scope>,
    _require: RuntimeLocal<'scope>,
) -> Result<RuntimeLocal<'scope>, Error> {
    let resources = spawner
        .as_ref()
        .map(RuntimeTaskSpawner::resource_account)
        .unwrap_or_default();
    let binding = Binding {
        capabilities: capabilities.clone(),
        spawner,
        state: Arc::new(BindingState(Arc::new(State::new(resources)))),
        dispatch: Arc::new(OnceLock::new()),
    };
    let object = scope.bare_object()?;
    for &(name, arity, call) in METHODS {
        let binding = binding.clone();
        let function = scope.native_closure(name, arity, &[], move |ctx, args, _| {
            call(&binding, ctx, args)
        })?;
        scope.set(object, name, function)?;
    }
    Ok(object)
}

impl Binding {
    fn dispatch(&self, ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        let function = args.first().ok_or_else(|| failed("missing dispatcher"))?;
        if self.dispatch.get().is_some() {
            return Err(failed("dispatcher already installed"));
        }
        let root = ctx.persistent_root_insert(*function);
        if self.dispatch.set(root).is_err() {
            let _ = ctx.persistent_root_remove(root);
            return Err(failed("dispatcher already installed"));
        }
        Ok(Value::undefined())
    }

    fn route(&self) -> Result<Route, Error> {
        let spawner = self
            .spawner
            .clone()
            .filter(|s| s.io_handle().is_some())
            .ok_or_else(|| failed("requires a runtime event loop"))?;
        let dispatch = *self
            .dispatch
            .get()
            .ok_or_else(|| failed("dispatcher is not installed"))?;
        Ok(Route { spawner, dispatch })
    }

    fn endpoint(&self, ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<(String, u16), Error> {
        let host = runtime_arg_to_string(args, 0, ctx.heap());
        if !self.capabilities.net.matches(&host) {
            return Err(failed(format!("network access denied for {host}")));
        }
        let port = u16::try_from(id(args, 1)?).map_err(|_| failed("port is out of range"))?;
        Ok((host, port))
    }

    fn listen(&self, ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        let (host, port) = self.endpoint(ctx, args)?;
        let route = self.route()?;
        let tls = if args.get(2).is_some_and(|v| !v.is_undefined()) {
            let cert = runtime_arg_to_string(args, 2, ctx.heap());
            let key = runtime_arg_to_string(args, 3, ctx.heap());
            Some(tls::server(&cert, &key).map_err(failed)?)
        } else {
            None
        };
        let listener = std::net::TcpListener::bind((host.as_str(), port)).map_err(failed)?;
        listener.set_nonblocking(true).map_err(failed)?;
        let address = listener.local_addr().map_err(failed)?;
        let io = route.spawner.io_handle().expect("validated I/O runtime");
        let listener = {
            let _entered = io.enter();
            tokio::net::TcpListener::from_std(listener).map_err(failed)?
        };
        let handle = self.state.next().map_err(failed)?;
        // Marshal before starting the task so a VM allocation failure closes the listener.
        let out = ctx.scope(|mut scope| {
            let object = scope.object()?;
            let id = scope.number(f64::from(handle));
            let port = scope.number(f64::from(address.port()));
            let host = scope.string(&address.ip().to_string())?;
            let family = scope.string(if address.is_ipv4() { "IPv4" } else { "IPv6" })?;
            scope.set(object, "id", id)?;
            scope.set(object, "port", port)?;
            scope.set(object, "address", host)?;
            scope.set(object, "family", family)?;
            Ok::<Value, Error>(scope.finish(object))
        })?;
        self.state.listen(listener, handle, tls, route, &io);
        Ok(out)
    }

    fn connect(&self, ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        let (host, port) = self.endpoint(ctx, args)?;
        let route = self.route()?;
        let tls = if args.get(2).and_then(|v| v.as_boolean()).unwrap_or(false) {
            let ca = args
                .get(3)
                .filter(|v| !v.is_undefined())
                .map(|_| runtime_arg_to_string(args, 3, ctx.heap()));
            Some(tls::client(ca.as_deref()).map_err(failed)?)
        } else {
            None
        };
        let io = route.spawner.io_handle().expect("validated I/O runtime");
        let handle = self.state.next().map_err(failed)?;
        self.state.connect(host, port, handle, tls, route, &io);
        Ok(Value::number_f64(f64::from(handle)))
    }

    fn request(&self, ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        let client = id(args, 0)?;
        let headers = pairs(ctx, *args.get(1).ok_or_else(|| failed("missing headers"))?)?;
        let end = args.get(2).and_then(|v| v.as_boolean()).unwrap_or(false);
        let request = transport::build_request(headers).map_err(failed)?;
        let stream = self.state.request(client, request, end).map_err(failed)?;
        Ok(Value::number_f64(f64::from(stream)))
    }

    fn respond(&self, ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        let stream = id(args, 0)?;
        let headers = pairs(ctx, *args.get(1).ok_or_else(|| failed("missing headers"))?)?;
        let end = args.get(2).and_then(|v| v.as_boolean()).unwrap_or(false);
        let response = transport::build_response(headers).map_err(failed)?;
        let body = args
            .get(3)
            .filter(|value| !value.is_undefined())
            .map(|value| self.body(ctx, *value))
            .transpose()?;
        self.state
            .write(stream, Write::Head(response, end, body))
            .map_err(failed)?;
        Ok(Value::undefined())
    }

    fn read(&self, _ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        self.state.read(id(args, 0)?);
        Ok(Value::undefined())
    }

    fn write(&self, ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        let stream = id(args, 0)?;
        let payload = self.body(
            ctx,
            *args.get(1).ok_or_else(|| failed("expected a byte view"))?,
        )?;
        self.state
            .write(stream, Write::Data(payload))
            .map_err(failed)?;
        Ok(Value::undefined())
    }

    fn body(&self, ctx: &Ctx<'_>, value: Value) -> Result<QueuedPayload, Error> {
        let heap = ctx.heap();
        let view = value
            .as_typed_array(heap)
            .ok_or_else(|| failed("expected a byte view"))?;
        let offset = view.byte_offset(heap);
        let size = view.byte_length(heap);
        view.buffer(heap).with_bytes(heap, |bytes| {
            let end = offset
                .checked_add(size)
                .ok_or_else(|| failed("invalid byte view"))?;
            let source = bytes
                .get(offset..end)
                .ok_or_else(|| failed("invalid byte view"))?;
            self.state.payloads.copy_from(source).map_err(failed)
        })
    }

    fn end(&self, _ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        self.state.write(id(args, 0)?, Write::End).map_err(failed)?;
        Ok(Value::undefined())
    }

    fn reset(&self, _ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        self.state.reset(id(args, 0)?, id(args, 1)?);
        Ok(Value::undefined())
    }

    fn close(&self, _ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        self.state.close(id(args, 0)?);
        Ok(Value::undefined())
    }

    fn hold(&self, _ctx: &mut Ctx<'_>, args: ValueWindow<'_>) -> Result<Value, Error> {
        let route = self.route()?;
        self.state.hold(
            id(args, 0)?,
            args.get(1).and_then(|v| v.as_boolean()).unwrap_or(true),
            &route,
        );
        Ok(Value::undefined())
    }
}

fn pairs(ctx: &mut Ctx<'_>, array: Value) -> Result<PairList, Error> {
    let len = ctx
        .array_length(array)
        .filter(|len| *len <= 512 && len % 2 == 0)
        .ok_or_else(|| failed("invalid header list"))?;
    ctx.scope(|mut scope| {
        let array = scope.value(array);
        let mut output = Vec::with_capacity(len / 2);
        let mut bytes = 0usize;
        for index in (0..len).step_by(2) {
            let name = scope.get(array, &index.to_string())?;
            let value = scope.get(array, &(index + 1).to_string())?;
            let name = scope.string_value(name)?;
            let value = scope.string_value(value)?;
            bytes = bytes.saturating_add(name.len()).saturating_add(value.len());
            if bytes > 64 * 1024 {
                return Err(failed("header list exceeds 64 KiB"));
            }
            output.push((name, value));
        }
        Ok(output)
    })
}

fn id(args: ValueWindow<'_>, index: usize) -> Result<u32, Error> {
    let value = args
        .get(index)
        .and_then(|v| v.as_f64())
        .filter(|v| *v >= 0.0 && *v <= f64::from(u32::MAX) && v.fract() == 0.0)
        .ok_or_else(|| failed("invalid handle or numeric option"))?;
    Ok(value as u32)
}

fn failed(error: impl std::fmt::Display) -> Error {
    runtime_type_error("node:http2", error.to_string())
}
