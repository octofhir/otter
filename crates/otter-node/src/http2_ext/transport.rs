//! HTTP/2 sessions, flow control and cancellation on the host I/O runtime.
//!
//! # Contents
//! - Bounded listener and client command tables.
//! - One protocol driver per connection and one duplex exchange per stream.
//! - HTTP/2 header conversion between the binding and the `http` crate.
//!
//! # Invariants
//! - Only the protocol library interprets bytes from the wire.
//! - Receive credit follows JS read demand. Write completion waits for send credit.
//! - The JS and wire sides use one stream ID until both halves finish or reset.
//! - Listen and dial admission belongs to the binding above this module.
//!
//! # See also
//! - `super::Route` delivers owned events through the runtime task queue.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};
use std::time::Duration;

use bytes::Bytes;
use h2::{Reason, RecvStream, SendStream};
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, Uri, uri};
use otter_runtime::{ResourceAccount, RuntimeKeepAlive, RuntimeLiveness};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    runtime::Handle,
    sync::{Notify, mpsc, watch},
    task::JoinSet,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::{Payload, Route, tls};
use crate::transport_payload::{QueuedPayload, TransportPayloadBudget};

pub(super) type PairList = Vec<(String, String)>;
type Failure = Box<dyn std::error::Error + Send + Sync>;
pub(super) type Outcome<T = ()> = Result<T, Failure>;

const STREAM_LIMIT: u32 = 128;
const SESSION_LIMIT: usize = 1024;
const HEADER_LIMIT: u32 = 64 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) enum Write {
    Head(Response<()>, bool, Option<QueuedPayload>),
    Data(QueuedPayload),
    End,
}

struct Stop {
    signal: watch::Sender<bool>,
    keep_alive: Mutex<Option<RuntimeKeepAlive>>,
}

impl Stop {
    fn new(route: &Route) -> (Arc<Self>, watch::Receiver<bool>) {
        let (signal, receiver) = watch::channel(false);
        let hold = route.spawner.retain_keep_alive(RuntimeLiveness::Ref);
        (
            Arc::new(Self {
                signal,
                keep_alive: Mutex::new(Some(hold)),
            }),
            receiver,
        )
    }

    fn hold(&self, keep: bool, route: &Route) {
        let mut slot = self.keep_alive.lock().expect("HTTP/2 hold poisoned");
        match (keep, slot.is_some()) {
            (true, false) => *slot = Some(route.spawner.retain_keep_alive(RuntimeLiveness::Ref)),
            (false, true) => *slot = None,
            _ => {}
        }
    }

    fn close(&self) {
        self.signal.send_replace(true);
    }
}

struct Stream {
    outgoing: mpsc::Sender<Write>,
    read: Notify,
    reset: watch::Sender<Option<u32>>,
}

struct IncomingControl {
    shared: Arc<Stream>,
    outgoing: mpsc::Receiver<Write>,
    reset: watch::Receiver<Option<u32>>,
}

impl IncomingControl {
    fn new() -> Self {
        // Duplex has one pending write. The head and end can coexist with it.
        let (send, outgoing) = mpsc::channel(4);
        let (reset, reset_rx) = watch::channel(None);
        Self {
            shared: Arc::new(Stream {
                outgoing: send,
                read: Notify::new(),
                reset,
            }),
            outgoing,
            reset: reset_rx,
        }
    }
}

struct OutboundRequest {
    id: u32,
    head: Request<()>,
    end: bool,
    control: IncomingControl,
}

pub(super) struct State {
    ids: AtomicU32,
    stops: Mutex<HashMap<u32, Arc<Stop>>>,
    clients: Mutex<HashMap<u32, mpsc::Sender<OutboundRequest>>>,
    streams: Mutex<HashMap<u32, Arc<Stream>>>,
    pub(super) payloads: TransportPayloadBudget,
}

impl State {
    pub(super) fn new(resources: ResourceAccount) -> Self {
        Self {
            ids: AtomicU32::new(1),
            stops: Mutex::default(),
            clients: Mutex::default(),
            streams: Mutex::default(),
            payloads: TransportPayloadBudget::standard(resources),
        }
    }

    pub(super) fn next(&self) -> Outcome<u32> {
        self.ids
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| "HTTP/2 handle space is exhausted".into())
    }

    pub(super) fn listen(
        self: &Arc<Self>,
        socket: TcpListener,
        id: u32,
        tls: Option<TlsAcceptor>,
        route: Route,
        io: &Handle,
    ) {
        let (control, stop) = self.register_stop(id, &route);
        let state = self.clone();
        io.spawn(async move {
            let mut sessions = JoinSet::new();
            let mut stop_accepting = stop.clone();
            loop {
                tokio::select! {
                    biased;
                    _ = stop_accepting.changed() => break,
                    _ = sessions.join_next(), if !sessions.is_empty() => {},
                    accepted = socket.accept(), if sessions.len() < SESSION_LIMIT => {
                        let Ok((socket, _)) = accepted else { break; };
                        let route = route.clone();
                        let state = state.clone();
                        let stop = stop.clone();
                        let tls = tls.clone();
                        sessions.spawn(async move {
                            let _ = socket.set_nodelay(true);
                            if let Some(tls) = tls {
                                let mut handshake_stop = stop.clone();
                                let result = tokio::select! {
                                    biased;
                                    _ = handshake_stop.changed() => return,
                                    result = tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.accept(socket)) => result,
                                };
                                let Ok(Ok(socket)) = result else { return; };
                                if tls::check_protocol(socket.get_ref().1.alpn_protocol()).is_ok() {
                                    state.server_session(socket, id, route, stop).await;
                                }
                            } else {
                                state.server_session(socket, id, route, stop).await;
                            }
                        });
                    }
                }
            }
            drop(socket);
            control.close();
            while sessions.join_next().await.is_some() {}
            state.stops.lock().expect("HTTP/2 stop table poisoned").remove(&id);
            route.emit("serverClose", id, Payload::None).await;
        });
    }

    async fn server_session(
        self: Arc<Self>,
        socket: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        listener: u32,
        route: Route,
        mut stopping: watch::Receiver<bool>,
    ) {
        let mut config = h2::server::Builder::new();
        config
            .max_concurrent_streams(STREAM_LIMIT)
            .max_header_list_size(HEADER_LIMIT);
        let handshake = config.handshake::<_, Bytes>(socket);
        let mut connection = tokio::select! {
            biased;
            _ = stopping.changed() => return,
            outcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake) => {
                let Ok(Ok(connection)) = outcome else { return; };
                connection
            }
        };
        let Ok(session) = self.next() else {
            return;
        };
        let (control, stop) = self.register_stop(session, &route);
        // The listener keeps its accepted sessions alive. Individual sessions can be ref'ed explicitly.
        control.hold(false, &route);
        if !route
            .emit("session", listener, Payload::Number(session))
            .await
        {
            self.stops
                .lock()
                .expect("HTTP/2 stop table poisoned")
                .remove(&session);
            return;
        }
        let (closed, session_end) = watch::channel(false);
        let mut session_stop = stop.clone();
        let mut exchanges = JoinSet::new();
        let mut graceful = false;
        loop {
            tokio::select! {
                biased;
                _ = session_stop.changed(), if !graceful => {
                    graceful = true;
                    connection.graceful_shutdown();
                }
                _ = stopping.changed(), if !graceful => {
                    graceful = true;
                    connection.graceful_shutdown();
                }
                _ = exchanges.join_next(), if !exchanges.is_empty() => {},
                accepted = connection.accept() => {
                    let Some(Ok((request, mut respond))) = accepted else { break; };
                    let Ok(stream) = self.next() else {
                        respond.send_reset(Reason::REFUSED_STREAM);
                        continue;
                    };
                    let wire = request.body().stream_id().as_u32();
                    let end = request.body().is_end_stream();
                    let headers = request_headers(&request);
                    let stream_control = IncomingControl::new();
                    self.insert_stream(stream, stream_control.shared.clone());
                    let route = route.clone();
                    let state = self.clone();
                    let session_end = session_end.clone();
                    exchanges.spawn(async move {
                        if route.emit("request", listener, Payload::Incoming { session, stream, wire, end, headers }).await {
                            state.exchange(stream, &route, stream_control, session_end,
                                async { Ok((!end).then(|| request.into_body())) }, Sender::Response(respond)).await;
                        } else {
                            state.remove_stream(stream);
                        }
                    });
                }
            }
        }
        closed.send_replace(true);
        while exchanges.join_next().await.is_some() {}
        self.stops
            .lock()
            .expect("HTTP/2 stop table poisoned")
            .remove(&session);
        route.emit("sessionClose", session, Payload::None).await;
    }

    pub(super) fn connect(
        self: &Arc<Self>,
        host: String,
        port: u16,
        id: u32,
        tls: Option<TlsConnector>,
        route: Route,
        io: &Handle,
    ) {
        let (control, stop) = self.register_stop(id, &route);
        let (tx, mut pending) = mpsc::channel(STREAM_LIMIT as usize);
        self.clients
            .lock()
            .expect("HTTP/2 client table poisoned")
            .insert(id, tx);
        let state = self.clone();
        io.spawn(async move {
            let result = state
                .client_session(host, port, id, tls, &route, stop, &mut pending)
                .await;
            state
                .clients
                .lock()
                .expect("HTTP/2 client table poisoned")
                .remove(&id);
            pending.close();
            while let Some(request) = pending.recv().await {
                state.remove_stream(request.id);
                route
                    .emit(
                        "streamError",
                        request.id,
                        Payload::Text("HTTP/2 session closed".into()),
                    )
                    .await;
                route.emit("streamClose", request.id, Payload::None).await;
            }
            if let Err(error) = result {
                route
                    .emit("sessionError", id, Payload::Text(error.to_string()))
                    .await;
            }
            state
                .stops
                .lock()
                .expect("HTTP/2 stop table poisoned")
                .remove(&id);
            route.emit("sessionClose", id, Payload::None).await;
            drop(control);
        });
    }

    async fn client_session(
        self: &Arc<Self>,
        host: String,
        port: u16,
        id: u32,
        tls: Option<TlsConnector>,
        route: &Route,
        mut stop: watch::Receiver<bool>,
        pending: &mut mpsc::Receiver<OutboundRequest>,
    ) -> Outcome {
        let establish = async {
            let socket = TcpStream::connect((host.as_str(), port)).await?;
            socket.set_nodelay(true)?;
            Ok::<_, Failure>(socket)
        };
        let socket = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(()),
            result = tokio::time::timeout(HANDSHAKE_TIMEOUT, establish) => result??,
        };
        if let Some(tls) = tls {
            let name = rustls::pki_types::ServerName::try_from(host)?;
            let socket = tokio::select! {
                biased;
                _ = stop.changed() => return Ok(()),
                result = tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.connect(name, socket)) => result??,
            };
            tls::check_protocol(socket.get_ref().1.alpn_protocol())?;
            self.client_connection(socket, id, route, stop, pending)
                .await
        } else {
            self.client_connection(socket, id, route, stop, pending)
                .await
        }
    }

    async fn client_connection(
        self: &Arc<Self>,
        socket: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
        id: u32,
        route: &Route,
        mut stop: watch::Receiver<bool>,
        pending: &mut mpsc::Receiver<OutboundRequest>,
    ) -> Outcome {
        let mut config = h2::client::Builder::new();
        config.max_header_list_size(HEADER_LIMIT);
        let establish = config.handshake::<_, Bytes>(socket);
        let (sender, connection) = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(()),
            result = tokio::time::timeout(HANDSHAKE_TIMEOUT, establish) => result??,
        };
        if !route.emit("connect", id, Payload::None).await {
            return Ok(());
        }
        // Poll the wire in this task while request futures wait for protocol credits.
        tokio::pin!(connection);
        let (closed, session_end) = watch::channel(false);
        let mut exchanges = JoinSet::new();
        let outcome = loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break Ok(()),
                result = &mut connection => break result.map_err(Failure::from),
                _ = exchanges.join_next(), if !exchanges.is_empty() => {},
                request = pending.recv(), if exchanges.len() < STREAM_LIMIT as usize => {
                    let Some(request) = request else { break Ok(()); };
                    let state = self.clone();
                    let route = route.clone();
                    let sender = sender.clone();
                    let mut session_end = session_end.clone();
                    exchanges.spawn(async move {
                        let stream = request.id;
                        let started = tokio::select! {
                            _ = session_end.changed() => Err(h2::Error::from(Reason::CANCEL)),
                            sender = sender.ready() => sender.and_then(|mut sender| sender.send_request(request.head, request.end)),
                        };
                        match started {
                            Ok((response, send)) => {
                                if !route.emit("ready", stream, Payload::Number(send.stream_id().as_u32())).await {
                                    state.remove_stream(stream);
                                    return;
                                }
                                let recv_route = route.clone();
                                state.exchange(stream, &route, request.control, session_end, async move {
                                    let response = response.await?;
                                    let headers = response_headers(&response);
                                    if !recv_route.emit("response", stream, Payload::Headers(headers)).await {
                                        return Err("isolate closed".into());
                                    }
                                            Ok(Some(response.into_body()))
                                }, Sender::Request(send, request.end)).await;
                            }
                            Err(error) => {
                                state.remove_stream(stream);
                                route.emit("streamError", stream, Payload::Text(error.to_string())).await;
                                route.emit("streamClose", stream, Payload::None).await;
                            }
                        }
                    });
                }
            }
        };
        closed.send_replace(true);
        while exchanges.join_next().await.is_some() {}
        outcome
    }

    fn register_stop(&self, id: u32, route: &Route) -> (Arc<Stop>, watch::Receiver<bool>) {
        let (stop, receiver) = Stop::new(route);
        self.stops
            .lock()
            .expect("HTTP/2 stop table poisoned")
            .insert(id, stop.clone());
        (stop, receiver)
    }

    fn insert_stream(&self, id: u32, stream: Arc<Stream>) {
        self.streams
            .lock()
            .expect("HTTP/2 stream table poisoned")
            .insert(id, stream);
    }

    fn remove_stream(&self, id: u32) {
        self.streams
            .lock()
            .expect("HTTP/2 stream table poisoned")
            .remove(&id);
    }

    fn stream(&self, id: u32) -> Option<Arc<Stream>> {
        self.streams
            .lock()
            .expect("HTTP/2 stream table poisoned")
            .get(&id)
            .cloned()
    }

    pub(super) fn request(&self, client: u32, head: Request<()>, end: bool) -> Outcome<u32> {
        let tx = self
            .clients
            .lock()
            .expect("HTTP/2 client table poisoned")
            .get(&client)
            .cloned()
            .ok_or("HTTP/2 session is closed")?;
        let id = self.next()?;
        let control = IncomingControl::new();
        self.insert_stream(id, control.shared.clone());
        if tx
            .try_send(OutboundRequest {
                id,
                head,
                end,
                control,
            })
            .is_err()
        {
            self.remove_stream(id);
            return Err("HTTP/2 request queue is closed or full".into());
        }
        Ok(id)
    }

    pub(super) fn write(&self, id: u32, message: Write) -> Outcome {
        let stream = self.stream(id).ok_or("HTTP/2 stream is closed")?;
        stream
            .outgoing
            .try_send(message)
            .map_err(|_| "HTTP/2 write queue is closed or full")?;
        Ok(())
    }

    pub(super) fn read(&self, id: u32) {
        if let Some(stream) = self.stream(id) {
            stream.read.notify_one();
        }
    }

    pub(super) fn reset(&self, id: u32, reason: u32) {
        if let Some(stream) = self.stream(id) {
            stream.reset.send_replace(Some(reason));
        }
    }

    pub(super) fn close(&self, id: u32) {
        if let Some(stop) = self
            .stops
            .lock()
            .expect("HTTP/2 stop table poisoned")
            .get(&id)
        {
            stop.close();
        }
    }

    pub(super) fn close_all(&self) {
        for stop in self
            .stops
            .lock()
            .expect("HTTP/2 stop table poisoned")
            .values()
        {
            stop.close();
        }
        for stream in self
            .streams
            .lock()
            .expect("HTTP/2 stream table poisoned")
            .values()
        {
            stream.reset.send_replace(Some(u32::from(Reason::CANCEL)));
        }
    }

    pub(super) fn hold(&self, id: u32, keep: bool, route: &Route) {
        if let Some(stop) = self
            .stops
            .lock()
            .expect("HTTP/2 stop table poisoned")
            .get(&id)
        {
            stop.hold(keep, route);
        }
    }

    async fn exchange(
        &self,
        id: u32,
        route: &Route,
        control: IncomingControl,
        mut session_end: watch::Receiver<bool>,
        receiver: impl Future<Output = Outcome<Option<RecvStream>>>,
        mut sender: Sender,
    ) {
        let IncomingControl {
            shared,
            outgoing,
            mut reset,
        } = control;
        let read = async {
            let Some(mut input) = receiver.await? else {
                return Ok(());
            };
            while !input.is_end_stream() {
                shared.read.notified().await;
                let Some(chunk) = input.data().await else {
                    break;
                };
                let bytes = chunk?;
                let length = bytes.len();
                let payload = self.payloads.copy_from(&bytes)?;
                if !route.emit("data", id, Payload::Bytes(payload)).await {
                    return Err("isolate closed".into());
                }
                input.flow_control().release_capacity(length)?;
            }
            if let Some(trailers) = input.trailers().await? {
                route
                    .emit(
                        "trailers",
                        id,
                        Payload::Headers(ordinary_headers(&trailers)),
                    )
                    .await;
            }
            route.emit("end", id, Payload::None).await;
            Ok(())
        };
        let result = {
            let write = sender.send(outgoing, route, id);
            tokio::select! {
                biased;
                _ = reset.changed() => Ok(()),
                result = join_halves(read, write) => result,
                _ = session_end.changed() => Err("HTTP/2 session closed".into()),
            }
        };
        if let Some(reason) = *reset.borrow() {
            sender.reset(Reason::from(reason));
        }
        self.remove_stream(id);
        if let Err(error) = result {
            route
                .emit("streamError", id, Payload::Text(error.to_string()))
                .await;
        }
        route.emit("streamClose", id, Payload::None).await;
    }
}

async fn join_halves(
    left: impl Future<Output = Outcome>,
    right: impl Future<Output = Outcome>,
) -> Outcome {
    tokio::try_join!(left, right).map(|_| ())
}

enum Sender {
    Request(SendStream<Bytes>, bool),
    Response(h2::server::SendResponse<Bytes>),
}

impl Sender {
    fn reset(&mut self, reason: Reason) {
        match self {
            Self::Request(stream, _) => stream.send_reset(reason),
            Self::Response(response) => response.send_reset(reason),
        }
    }

    async fn send(&mut self, mut output: mpsc::Receiver<Write>, route: &Route, id: u32) -> Outcome {
        let initial_body = if let Self::Response(respond) = self {
            let Some(Write::Head(headers, end, body)) = output.recv().await else {
                return Err("HTTP/2 response headers are missing".into());
            };
            *self = Self::Request(respond.send_response(headers, end && body.is_none())?, end);
            body
        } else {
            None
        };
        let Self::Request(stream, ended) = self else {
            unreachable!()
        };
        if let Some(body) = initial_body {
            send_data(stream, body, *ended).await?;
            if !route.emit("writeDone", id, Payload::None).await {
                return Err("isolate closed".into());
            }
        }
        if *ended {
            return Ok(());
        }
        while let Some(message) = output.recv().await {
            match message {
                Write::Data(payload) => {
                    send_data(stream, payload, false).await?;
                    if !route.emit("writeDone", id, Payload::None).await {
                        return Err("isolate closed".into());
                    }
                }
                Write::End => {
                    stream.send_data(Bytes::new(), true)?;
                    *ended = true;
                    route.emit("writeDone", id, Payload::None).await;
                    return Ok(());
                }
                Write::Head(..) => return Err("HTTP/2 headers were already sent".into()),
            }
        }
        Ok(())
    }
}

async fn send_data(stream: &mut SendStream<Bytes>, payload: QueuedPayload, end: bool) -> Outcome {
    let (bytes, _lease) = payload.into_parts();
    let mut data = Bytes::from(bytes);
    if data.is_empty() && end {
        stream.send_data(data, true)?;
        return Ok(());
    }
    while !data.is_empty() {
        stream.reserve_capacity(data.len().min(16 * 1024));
        let Some(credit) = poll_fn(|ctx| stream.poll_capacity(ctx)).await else {
            return Err("HTTP/2 stream reset while sending".into());
        };
        let size = credit?.min(data.len());
        if size != 0 {
            let chunk = data.split_to(size);
            stream.send_data(chunk, end && data.is_empty())?;
        }
    }
    Ok(())
}

fn ordinary_headers(headers: &HeaderMap) -> PairList {
    headers
        .iter()
        .map(|(key, value)| {
            (
                key.as_str().into(),
                value
                    .as_bytes()
                    .iter()
                    .map(|&byte| char::from(byte))
                    .collect(),
            )
        })
        .collect()
}

fn request_headers(request: &Request<RecvStream>) -> PairList {
    let mut pairs = Vec::with_capacity(request.headers().len() + 4);
    pairs.push((":method".into(), request.method().as_str().into()));
    if let Some(path) = request.uri().path_and_query() {
        pairs.push((":path".into(), path.as_str().into()));
    }
    if let Some(authority) = request.uri().authority() {
        pairs.push((":authority".into(), authority.as_str().into()));
    }
    if let Some(scheme) = request.uri().scheme_str() {
        pairs.push((":scheme".into(), scheme.into()));
    }
    pairs.extend(ordinary_headers(request.headers()));
    pairs
}

fn response_headers(response: &Response<RecvStream>) -> PairList {
    let mut pairs = vec![(":status".into(), response.status().as_str().into())];
    pairs.extend(ordinary_headers(response.headers()));
    pairs
}

fn add_header(map: &mut HeaderMap, key: &str, value: &str) -> Outcome {
    let value = value
        .chars()
        .map(|ch| u8::try_from(u32::from(ch)))
        .collect::<Result<Vec<_>, _>>()?;
    map.append(
        HeaderName::from_bytes(key.as_bytes())?,
        HeaderValue::from_bytes(&value)?,
    );
    Ok(())
}

pub(super) fn build_request(headers: PairList) -> Outcome<Request<()>> {
    let mut method = None;
    let mut path = None;
    let mut scheme = None;
    let mut authority = None;
    let mut request = Request::new(());
    for (key, value) in headers {
        match key.as_str() {
            ":method" if method.is_none() => method = Some(value.parse::<http::Method>()?),
            ":authority" if authority.is_none() => {
                authority = Some(value.parse::<uri::Authority>()?)
            }
            ":path" if path.is_none() => path = Some(value.parse::<uri::PathAndQuery>()?),
            ":scheme" if scheme.is_none() => scheme = Some(value.parse::<uri::Scheme>()?),
            key if !key.starts_with(':') => add_header(request.headers_mut(), key, &value)?,
            _ => return Err("invalid or duplicate HTTP/2 request pseudo-header".into()),
        }
    }
    let method = method.unwrap_or(http::Method::GET);
    let mut target = Uri::builder().authority(authority.ok_or("missing :authority")?);
    if method != http::Method::CONNECT {
        target = target
            .scheme(scheme.unwrap_or(uri::Scheme::HTTP))
            .path_and_query(path.unwrap_or_else(|| uri::PathAndQuery::from_static("/")));
    }
    *request.uri_mut() = target.build()?;
    *request.method_mut() = method;
    *request.version_mut() = http::Version::HTTP_2;
    Ok(request)
}

pub(super) fn build_response(headers: PairList) -> Outcome<Response<()>> {
    let mut response = Response::new(());
    let mut status = None;
    for (key, value) in headers {
        match key.as_str() {
            ":status" if status.is_none() => {
                status = Some(StatusCode::from_bytes(value.as_bytes())?)
            }
            key if !key.starts_with(':') => add_header(response.headers_mut(), key, &value)?,
            _ => return Err("invalid or duplicate HTTP/2 response pseudo-header".into()),
        }
    }
    let status = status.unwrap_or(StatusCode::OK);
    if status.is_informational() {
        return Err("respond requires a final HTTP status".into());
    }
    *response.status_mut() = status;
    *response.version_mut() = http::Version::HTTP_2;
    Ok(response)
}
