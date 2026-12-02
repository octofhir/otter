'use strict';

// StreamBase-analog handle over the host net native. `tcp_wrap` and
// `pipe_wrap` subclass `StreamHandle`; this module owns the handle tables
// and installs the host event dispatcher the native loops call into
// (`__otterNetDeliver`).
//
// `readStop` stops the native read loop and parks whatever is already in
// flight in a per-handle queue that `readStart` replays in order, so the
// `onread` contract (including `streamBaseState` words and EOF) matches
// what vendored `internal/stream_base_commons` expects. Writes and
// shutdowns complete asynchronously through `writeDone`/`shutdownDone`
// acknowledgements from the native writer task.

const { internalBinding } = require('internal/bootstrap/realm');
const {
  streamBaseState,
  kReadBytesOrError,
  kArrayBufferOffset,
  kBytesWritten,
  kLastWriteWasAsync,
} = internalBinding('stream_wrap');
const uv = internalBinding('uv');
const { Buffer } = require('buffer');

const native = require('internal/otter/net');

// One live wrap per native connection id / server id / connect token.
const connections = new Map();
const servers = new Map();
const pendingConnects = new Map();
const pendingWrites = new Map();
const pendingShutdowns = new Map();
let nextConnectToken = 1;
let nextWriteToken = 1;

function uvCode(codeName) {
  const numeric = uv[`UV_${codeName}`];
  if (typeof numeric === 'number') return numeric;
  return uv.UV_UNKNOWN ?? -4094;
}

class StreamHandle {
  constructor() {
    this._id = -1;
    // The descriptor this handle stands for, when the program named one.
    // A dialled connection is carried by the host and has none to give.
    this.fd = -1;
    this.reading = false;
    this.onread = null;
    this.onconnection = null;
    this.bytesRead = 0;
    this.bytesWritten = 0;
    this._parkedChunks = [];
    this._eofPending = false;
    this._eofDelivered = false;
    this._closed = false;
    this._serverId = -1;
    this._boundAddress = null;
    this._boundPort = 0;
    this._refed = true;
    this._userBuffer = null;
    this._pendingWriteCount = 0;
  }

  getAsyncId() { return -1; }

  // ---- lifecycle ----

  _adoptFd(id) {
    this._id = id;
    connections.set(id, this);
    this._updateHold();
  }

  // A connection holds the loop while it is reading or has writes in
  // flight (mirrors libuv's active-handle semantics): a paused, drained
  // socket lets the process exit.
  _updateHold() {
    if (this._id === -1) return;
    native.hold(this._id, this._refed && (this.reading || this._pendingWriteCount > 0));
  }

  close(callback) {
    if (!this._closed) {
      this._closed = true;
      if (this._id !== -1) {
        connections.delete(this._id);
        try { native.close(this._id); } catch { /* already gone */ }
        this._id = -1;
      }
      if (this._serverId !== -1) {
        servers.delete(this._serverId);
        try { native.close(this._serverId); } catch { /* already gone */ }
        this._serverId = -1;
      }
    }
    // The close callback is a libuv close event: it runs on a later loop
    // turn, after every already-queued nextTick (including the stream's
    // emitCloseNT). A microtask here would let user close handlers run
    // before the stream stamped its own close state.
    if (typeof callback === 'function') setImmediate(callback);
  }

  ref() {
    this._refed = true;
    if (this._serverId !== -1) native.hold(this._serverId, true);
    this._updateHold();
  }

  unref() {
    this._refed = false;
    if (this._serverId !== -1) native.hold(this._serverId, false);
    this._updateHold();
  }

  // ---- reading ----

  readStart() {
    this.reading = true;
    if (this._id !== -1 && !this._closed) native.setReading(this._id, true);
    this._updateHold();
    if (this._parkedChunks.length > 0 || this._eofPending) {
      queueMicrotask(() => this._drainParked());
    }
    return 0;
  }

  // Stopping the socket, not only the delivery: a peer flooding a paused
  // connection backs up in its own send buffer instead of being read into
  // an unbounded park queue.
  readStop() {
    this.reading = false;
    if (this._id !== -1 && !this._closed) native.setReading(this._id, false);
    this._updateHold();
    return 0;
  }

  useUserBuffer(buffer) {
    this._userBuffer = buffer;
    return true;
  }

  _drainParked() {
    while (this.reading && this._parkedChunks.length > 0) {
      this._deliverChunk(this._parkedChunks.shift());
    }
    if (this.reading && this._parkedChunks.length === 0 && this._eofPending) {
      this._eofPending = false;
      this._deliverEof();
    }
  }

  _onData(payload) {
    // The host hands over the `ArrayBuffer` that owns the read bytes, so the
    // Buffer is a view onto it rather than a fresh per-byte decode.
    const chunk = Buffer.from(payload);
    if (!this.reading || this._parkedChunks.length > 0) {
      this._parkedChunks.push(chunk);
      return;
    }
    this._deliverChunk(chunk);
  }

  _onEnd() {
    if (!this.reading || this._parkedChunks.length > 0) {
      this._eofPending = true;
      return;
    }
    this._deliverEof();
  }

  _deliverChunk(chunk) {
    if (typeof this.onread !== 'function' || this._closed) return;
    // `useUserBuffer` readers consume from their own buffer: fill it and
    // report the byte count; oversized chunks re-park their remainder.
    if (this._userBuffer !== null) {
      const target = this._userBuffer;
      const take = Math.min(chunk.length, target.length);
      target.set(chunk.subarray(0, take), 0);
      if (take < chunk.length) {
        this._parkedChunks.unshift(chunk.subarray(take));
        queueMicrotask(() => this._drainParked());
      }
      this.bytesRead += take;
      streamBaseState[kReadBytesOrError] = take;
      streamBaseState[kArrayBufferOffset] = 0;
      // `onStreamRead` returns the next generated buffer when the reader
      // supplies buffers through a generator; adopt it for the next chunk.
      const next = this.onread(undefined);
      if (next !== undefined && next !== null) this._userBuffer = next;
      return;
    }
    // Counts only bytes handed to `onread`: a paused handle parks chunks
    // and reports 0, the way an unstarted libuv reader would.
    this.bytesRead += chunk.length;
    streamBaseState[kReadBytesOrError] = chunk.length;
    streamBaseState[kArrayBufferOffset] = chunk.byteOffset;
    this.onread(chunk.buffer);
  }

  _deliverEof() {
    if (this._eofDelivered || this._closed) return;
    this._eofDelivered = true;
    if (typeof this.onread !== 'function') return;
    streamBaseState[kReadBytesOrError] = uv.UV_EOF;
    streamBaseState[kArrayBufferOffset] = 0;
    this.onread(undefined);
  }

  // A failed read surfaces as a negative errno through `onread`, which
  // `onStreamRead` turns into an ErrnoException-driven destroy.
  _onReadError(codeName) {
    if (this._eofDelivered || this._closed) return;
    this._eofDelivered = true;
    if (typeof this.onread !== 'function') return;
    streamBaseState[kReadBytesOrError] = uvCode(codeName);
    streamBaseState[kArrayBufferOffset] = 0;
    this.onread(undefined);
  }

  // ---- writing ----
  //
  // Writes complete asynchronously: the native writer task acknowledges
  // each tokened write with a `writeDone` event, and the wrap fires the
  // request's `oncomplete` with the libuv-shaped status. A broken pipe
  // therefore reaches the stream as a write error, exactly where Node's
  // `onWriteComplete` expects it.

  _writeBytes(req, payload) {
    if (this._id === -1 || this._closed) return uvCode('EBADF');
    const token = nextWriteToken;
    let result;
    try {
      result = native.write(this._id, payload, token, this._pendingWriteCount === 0);
    } catch (error) {
      return uvCode(error?.code ?? 'EPIPE');
    }
    if (result === undefined) return uvCode('EBADF');
    const queued = result < 0;
    const bytes = queued ? -result - 1 : result;
    if (queued) {
      nextWriteToken++;
      this._pendingWriteCount++;
      this._updateHold();
      pendingWrites.set(token, { handle: this, req });
    }
    this.bytesWritten += bytes;
    streamBaseState[kBytesWritten] = bytes;
    streamBaseState[kLastWriteWasAsync] = queued ? 1 : 0;
    return 0;
  }

  writeBuffer(req, buffer) { return this._writeBytes(req, buffer); }
  writeUtf8String(req, data) { return this._writeBytes(req, data); }
  writeLatin1String(req, data) { return this._writeBytes(req, Buffer.from(data, 'latin1')); }
  writeAsciiString(req, data) { return this._writeBytes(req, Buffer.from(data, 'ascii')); }
  writeUcs2String(req, data) { return this._writeBytes(req, Buffer.from(data, 'ucs2')); }

  writev(req, chunks, allBuffers) {
    // Empty entries carry callbacks at the Writable layer but no wire bytes.
    // A vector with one payload uses the same write and completion as a scalar.
    const stride = allBuffers ? 1 : 2;
    let first = -1;
    for (let i = 0; i < chunks.length; i += stride) {
      if (chunks[i].length === 0) continue;
      if (first !== -1) {
        if (allBuffers) return this._writeBytes(req, Buffer.concat(chunks));
        const parts = [];
        for (let j = first; j < chunks.length; j += 2) {
          const chunk = chunks[j];
          if (chunk.length !== 0) {
            parts.push(typeof chunk === 'string' ? Buffer.from(chunk, chunks[j + 1]) : chunk);
          }
        }
        return this._writeBytes(req, Buffer.concat(parts));
      }
      first = i;
    }
    if (first === -1) return this._writeBytes(req, '');
    const chunk = chunks[first];
    if (typeof chunk !== 'string' || chunks[first + 1] === 'utf8' || chunks[first + 1] === 'utf-8') {
      return this._writeBytes(req, chunk);
    }
    return this._writeBytes(req, Buffer.from(chunk, chunks[first + 1]));
  }

  shutdown(req) {
    if (this._id === -1 || this._closed) return uvCode('ENOTCONN');
    // The End marker flushes everything queued ahead of it before the
    // write half closes; completion arrives as a `shutdownDone` event.
    const token = nextWriteToken++;
    pendingShutdowns.set(token, req);
    try {
      native.end(this._id, token);
    } catch {
      pendingShutdowns.delete(token);
      return uvCode('ENOTCONN');
    }
    return 0;
  }

  // ---- names ----

  _fillName(out, which) {
    const id = this._id !== -1 ? this._id : this._serverId;
    if (id === -1) {
      if (this._boundAddress !== null) {
        out.address = this._boundAddress;
        out.port = this._boundPort;
        out.family = this._boundAddress.includes(':') ? 'IPv6' : 'IPv4';
        return 0;
      }
      return uvCode('EBADF');
    }
    const name = native.address(id, which);
    if (name === undefined || name === null) return uvCode('ENOTCONN');
    Object.assign(out, name);
    return 0;
  }

  getsockname(out) { return this._fillName(out, 'local'); }
  getpeername(out) { return this._fillName(out, 'remote'); }

  // ---- socket options (accepted, mostly no-ops on the host) ----

  // libuv reports option failures through the return code; a socket that
  // closed under a deferred `setNoDelay` must not throw into the caller.
  setNoDelay(enable) {
    if (this._id === -1 || this._closed) return uvCode('EBADF');
    try {
      native.setOption(this._id, 'setNoDelay', enable !== false);
    } catch (error) {
      return uvCode(error?.code ?? 'EINVAL');
    }
    return 0;
  }

  setKeepAlive(_enable, _delay) { return 0; }
  setSimultaneousAccepts(_enable) { return 0; }
  setBlocking(_blocking) { return 0; }
  setTypeOfService(_tos) { return 0; }
  getTypeOfService() { return 0; }
  setPendingInstances(_instances) { return 0; }
  fchmod(_mode) { return 0; }

  // Take over a descriptor the program already has. The host carries it the
  // way it carries a connection, so everything below this line — reading,
  // writing, the hold on the loop — is the same as for a dialled socket.
  open(fd) {
    const id = native.openFd(fd);
    if (id < 0) return uvCode('EINVAL');
    this._adoptFd(id);
    this.fd = fd;
    return 0;
  }

  // §net.Socket.resetAndDestroy — SO_LINGER 0 close: the peer reads
  // ECONNRESET instead of a clean EOF.
  reset(callback) {
    if (this._closed || this._id === -1) {
      this.close(callback);
      return 0;
    }
    this._closed = true;
    connections.delete(this._id);
    try { native.reset(this._id); } catch { /* already gone */ }
    this._id = -1;
    if (typeof callback === 'function') setImmediate(callback);
    return 0;
  }
}

// ---- connect / listen plumbing shared by TCP and Pipe ----

function startConnect(handle, req, dial) {
  const token = nextConnectToken++;
  pendingConnects.set(token, { handle, req });
  try {
    dial(token);
  } catch (error) {
    pendingConnects.delete(token);
    const status = uvCode(error?.code ?? 'ECONNREFUSED');
    queueMicrotask(() => {
      if (typeof req.oncomplete === 'function') {
        req.oncomplete(status, handle, req, false, false);
      }
    });
  }
  return 0;
}

function startListen(handle, bind) {
  let bound;
  try {
    bound = bind();
  } catch (error) {
    // Only a failure the host classified is a listen error code. Anything
    // else — a missing capability, a runtime without an IO loop — is an
    // engine fault, and reporting it as EADDRINUSE sends the caller hunting
    // for a port conflict that never happened.
    if (error?.code === undefined) throw error;
    return uvCode(error.code);
  }
  handle._serverId = bound.handle;
  servers.set(bound.handle, handle);
  if (bound.address !== undefined) {
    handle._boundAddress = bound.address;
    handle._boundPort = bound.port ?? 0;
  }
  if (!handle._refed) native.hold(bound.handle, false);
  return 0;
}

// A listening socket that arrived over a channel is already accepting; the
// wrap only stands for it here, so it registers the id instead of binding.
function adoptServer(handle, id) {
  handle._serverId = id;
  servers.set(id, handle);
  handleClassByServer.set(id, handle.constructor);
  const name = native.address(id, 'local');
  if (name !== undefined && name !== null) {
    handle._boundAddress = name.address;
    handle._boundPort = name.port;
  }
  if (!handle._refed) native.hold(id, false);
}

function makeConnectionHandle(HandleClass, fd, remote) {
  const client = new HandleClass();
  client._adoptFd(fd);
  if (remote !== undefined && remote !== null && remote.address !== undefined) {
    client._remoteName = remote;
  }
  return client;
}

// The native loops dispatch here, on the isolate thread. Handle classes
// register their constructors so accepts materialize the right wrap type.
const handleClassByServer = new Map();

globalThis.__otterNetDeliver = function deliver(kind, first, second, third) {
  if (kind === 'accept') {
    const server = servers.get(first);
    if (server === undefined) {
      try { native.close(second); } catch { /* orphan */ }
      return;
    }
    const HandleClass = handleClassByServer.get(first) ?? server.constructor;
    const client = makeConnectionHandle(HandleClass, second, third);
    if (typeof server.onconnection === 'function') {
      server.onconnection(0, client);
    } else {
      client.close();
    }
    return;
  }
  if (kind === 'connect') {
    const entry = pendingConnects.get(first);
    pendingConnects.delete(first);
    if (entry === undefined) {
      try { native.close(second); } catch { /* orphan */ }
      return;
    }
    const { handle, req } = entry;
    if (handle._closed) {
      try { native.close(second); } catch { /* orphan */ }
      return;
    }
    handle._adoptFd(second);
    if (typeof req.oncomplete === 'function') {
      req.oncomplete(0, handle, req, true, true);
    }
    return;
  }
  if (kind === 'connectError') {
    const entry = pendingConnects.get(first);
    pendingConnects.delete(first);
    if (entry === undefined) return;
    const { handle, req } = entry;
    const status = uvCode(second);
    if (typeof req.oncomplete === 'function') {
      req.oncomplete(status, handle, req, false, false);
    }
    return;
  }
  if (kind === 'writeDone') {
    deliverWriteDone(second, third);
    return;
  }
  if (kind === 'shutdownDone') {
    deliverShutdownDone(second);
    return;
  }
  const handle = connections.get(first);
  if (handle === undefined) return;
  if (kind === 'data') handle._onData(second);
  else if (kind === 'end') handle._onEnd();
  else if (kind === 'readError') handle._onReadError(second);
};

function deliverWriteDone(token, codeName) {
  const entry = pendingWrites.get(token);
  pendingWrites.delete(token);
  if (entry === undefined) return;
  const { handle, req } = entry;
  handle._pendingWriteCount--;
  handle._updateHold();
  const status = codeName === undefined ? 0 : uvCode(codeName);
  if (typeof req.oncomplete === 'function') req.oncomplete.call(req, status);
}

function deliverShutdownDone(token) {
  const req = pendingShutdowns.get(token);
  pendingShutdowns.delete(token);
  if (req === undefined) return;
  if (typeof req.oncomplete === 'function') req.oncomplete.call(req, 0);
}
// Off the enumerable global surface: the Node harness flags unknown
// enumerable globals as leaks.
Object.defineProperty(globalThis, '__otterNetDeliver', { enumerable: false });

module.exports = {
  StreamHandle,
  adoptServer,
  startConnect,
  startListen,
  handleClassByServer,
  uvCode,
};
