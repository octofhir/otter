'use strict';
// WHATWG Streams — a practical implementation of ReadableStream /
// WritableStream / TransformStream and the encoding transform streams, over the
// existing Promise/queueMicrotask intrinsics. Default (non-byte) streams with
// start/pull/cancel and write/close/abort underlying source/sink hooks,
// backpressure via the writer `ready` promise, async iteration, tee, pipeTo /
// pipeThrough. Installed once at runtime bootstrap.

(function installWebStreams(global) {
  'use strict';

  function def(name, value) {
    Object.defineProperty(global, name, {
      value,
      writable: true,
      enumerable: false,
      configurable: true,
    });
  }

  const deferred = Promise.withResolvers.bind(Promise);
  const promiseThen = Function.prototype.call.bind(Promise.prototype.then);

  function sizeOf(strategy, chunk) {
    if (strategy && typeof strategy.size === 'function') {
      const n = Number(strategy.size(chunk));
      return Number.isFinite(n) && n >= 0 ? n : 0;
    }
    return 1;
  }

  // ---- ReadableStream ----
  const R = {
    stream: Symbol('stream'),
    state: Symbol('state'),
    queue: Symbol('queue'),
    queueSize: Symbol('queueSize'),
    controller: Symbol('controller'),
    reader: Symbol('reader'),
    storedError: Symbol('storedError'),
    pullPromise: Symbol('pullPromise'),
    closeRequested: Symbol('closeRequested'),
    source: Symbol('source'),
    hwm: Symbol('hwm'),
    strategy: Symbol('strategy'),
    readRequests: Symbol('readRequests'),
    started: Symbol('started'),
    // Set when something asked for more while a pull was already in flight.
    // A source is asked again because the demand arrived, not because the
    // last answer came back — asking on every answer never stops when the
    // source has nothing to give.
    pullAgain: Symbol('pullAgain'),
  };

  class ReadableStreamDefaultController {
    constructor(stream) { this[R.stream] = stream; }
    get desiredSize() {
      const s = this[R.stream];
      if (s[R.state] === 'errored') return null;
      if (s[R.state] === 'closed') return 0;
      return s[R.hwm] - s[R.queueSize];
    }
    enqueue(chunk) {
      const s = this[R.stream];
      if (s[R.state] !== 'readable') throw new TypeError('Cannot enqueue: stream is not readable');
      if (s[R.readRequests].length > 0) {
        const req = s[R.readRequests].shift();
        req.resolve({ value: chunk, done: false });
      } else {
        s[R.queue].push(chunk);
        s[R.queueSize] += sizeOf(s[R.strategy], chunk);
      }
      pullIfNeeded(s);
    }
    close() {
      const s = this[R.stream];
      if (s[R.state] !== 'readable') return;
      s[R.closeRequested] = true;
      if (s[R.queue].length === 0) closeStream(s);
    }
    error(e) { errorStream(this[R.stream], e); }
  }

  function closeStream(s) {
    s[R.state] = 'closed';
    if (s[R.readRequests].length > 0) {
      for (const req of s[R.readRequests].splice(0)) req.resolve({ value: undefined, done: true });
    }
    // A reader waiting with a view of its own is answered with that view and
    // nothing in it: an end reaches everyone waiting for a chunk, whichever
    // way they asked for one.
    const byob = pendingByobReads(s);
    if (byob !== null) {
      for (const req of byob) req.resolve({ value: sameView(req.view, 0), done: true });
    }
    if (s[R.reader] && s[R.reader]._closedDeferred) s[R.reader]._closedDeferred.resolve(undefined);
  }

  function errorStream(s, e) {
    if (s[R.state] !== 'readable') return;
    s[R.state] = 'errored';
    s[R.storedError] = e;
    s[R.queue].length = 0;
    s[R.queueSize] = 0;
    if (s[R.readRequests].length > 0) {
      for (const req of s[R.readRequests].splice(0)) req.reject(e);
    }
    const byob = pendingByobReads(s);
    if (byob !== null) {
      for (const req of byob) req.reject(e);
    }
    if (s[R.reader]) rejectReaderClosed(s[R.reader], e);
  }

  function ignoreClosedError() {}

  function rejectReaderClosed(reader, error) {
    const closed = reader._closedDeferred;
    if (closed) {
      // Streams marks this auxiliary rejection handled. The individual read
      // promises still reject, and an explicit await of reader.closed sees it.
      promiseThen(closed.promise, undefined, ignoreClosedError);
      closed.reject(error);
    }
  }

  // Take the reads waiting on a byte stream with views of their own.
  function pendingByobReads(s) {
    const c = s[R.controller];
    if (!c || !c[kByobReads]) return null;
    c[kByobRequest] = null;
    return c[kByobReads].length === 0 ? null : c[kByobReads].splice(0);
  }

  // Whether something asked for more while the source was answering, and
  // forget that it did.
  function takeAgain(s) {
    const again = s[R.pullAgain] === true;
    s[R.pullAgain] = false;
    return again;
  }

  function pullIfNeeded(s) {
    if (!s[R.started] || s[R.state] !== 'readable') return;
    if (s[R.pullPromise]) { s[R.pullAgain] = true; return; }
    const desired = s[R.hwm] - s[R.queueSize];
    if (desired <= 0 && s[R.readRequests].length === 0) return;
    const source = s[R.source];
    if (!source || typeof source.pull !== 'function') return;
    let result;
    try { result = source.pull(s[R.controller]); } catch (err) { errorStream(s, err); return; }
    s[R.pullPromise] = Promise.resolve(result).then(
      () => { s[R.pullPromise] = null; if (takeAgain(s)) pullIfNeeded(s); },
      (err) => { s[R.pullPromise] = null; errorStream(s, err); });
  }

  class ReadableStreamDefaultReader {
    constructor(stream) {
      if (!(stream instanceof ReadableStream)) throw new TypeError('Not a ReadableStream');
      if (stream[R.reader]) throw new TypeError('ReadableStream is already locked');
      this[R.stream] = stream;
      stream[R.reader] = this;
      this._closedDeferred = deferred();
      if (stream[R.state] === 'closed') this._closedDeferred.resolve(undefined);
      else if (stream[R.state] === 'errored') rejectReaderClosed(this, stream[R.storedError]);
    }
    get closed() { return this._closedDeferred ? this._closedDeferred.promise : Promise.reject(new TypeError('released')); }
    read() {
      const s = this[R.stream];
      if (!s) return Promise.reject(new TypeError('Reader released'));
      if (s[R.controller] instanceof ReadableByteStreamController) {
        return s[R.controller]._defaultRead();
      }
      if (s[R.queue].length > 0) {
        const chunk = s[R.queue].shift();
        s[R.queueSize] -= sizeOf(s[R.strategy], chunk);
        if (s[R.closeRequested] && s[R.queue].length === 0) closeStream(s);
        else pullIfNeeded(s);
        return Promise.resolve({ value: chunk, done: false });
      }
      if (s[R.state] === 'closed') return Promise.resolve({ value: undefined, done: true });
      if (s[R.state] === 'errored') return Promise.reject(s[R.storedError]);
      const req = deferred();
      s[R.readRequests].push(req);
      pullIfNeeded(s);
      return req.promise;
    }
    cancel(reason) {
      const s = this[R.stream];
      if (!s) return Promise.reject(new TypeError('Reader released'));
      return cancelStream(s, reason);
    }
    releaseLock() {
      const s = this[R.stream];
      if (!s) return;
      if (s[R.readRequests].length > 0) throw new TypeError('Cannot release a reader with pending reads');
      s[R.reader] = null;
      this[R.stream] = null;
      this._closedDeferred = null;
    }
  }

  function cancelStream(s, reason) {
    if (s[R.state] === 'closed') return Promise.resolve(undefined);
    if (s[R.state] === 'errored') return Promise.reject(s[R.storedError]);
    s[R.queue].length = 0;
    s[R.queueSize] = 0;
    const source = s[R.source];
    let result;
    try { result = source && typeof source.cancel === 'function' ? source.cancel(reason) : undefined; }
    catch (err) { return Promise.reject(err); }
    closeStream(s);
    return Promise.resolve(result).then(() => undefined);
  }

  // ---- Byte streams (ReadableStream `type: 'bytes'`) ----
  // A pragmatic byte stream: `enqueue` copies the view's bytes into a byte
  // queue that serves both default reads (as Uint8Array) and BYOB reads (copied
  // into the caller's view). `byobRequest` is surfaced while a BYOB read waits
  // so a pull source can fill the view directly and `respond`.
  const kByteQueue = Symbol('byteQueue');
  const kByteQueueSize = Symbol('byteQueueSize');
  const kByobReads = Symbol('byobReads');
  const kByobRequest = Symbol('byobRequest');

  function viewBytes(view) {
    return new Uint8Array(view.buffer, view.byteOffset, view.byteLength);
  }
  function sameView(view, length) {
    const Ctor = view.constructor;
    const elemBytes = view.BYTES_PER_ELEMENT || 1;
    return new Ctor(view.buffer, view.byteOffset, Math.floor(length / elemBytes));
  }
  function pullByte(s) {
    if (!s[R.started] || s[R.state] !== 'readable') return;
    if (s[R.pullPromise]) { s[R.pullAgain] = true; return; }
    const c = s[R.controller];
    const wants = s[R.readRequests].length > 0 || c[kByobReads].length > 0
      || s[R.hwm] - c[kByteQueueSize] > 0;
    if (!wants) return;
    const source = s[R.source];
    if (!source || typeof source.pull !== 'function') return;
    let result;
    try { result = source.pull(c); } catch (err) { errorStream(s, err); return; }
    s[R.pullPromise] = Promise.resolve(result).then(
      () => { s[R.pullPromise] = null; if (takeAgain(s)) pullByte(s); },
      (err) => { s[R.pullPromise] = null; errorStream(s, err); });
  }

  class ReadableStreamBYOBRequest {
    constructor(controller, view) { this[R.controller] = controller; this._view = view; }
    get view() { return this._view; }
    respond(bytesWritten) { this[R.controller]._respond(bytesWritten); }
    respondWithNewView(view) { this[R.controller]._respondWithView(view); }
  }
  Object.defineProperty(ReadableStreamBYOBRequest.prototype, Symbol.toStringTag,
    { value: 'ReadableStreamBYOBRequest', configurable: true });

  class ReadableByteStreamController {
    constructor(stream) {
      this[R.stream] = stream;
      this[kByteQueue] = [];
      this[kByteQueueSize] = 0;
      this[kByobReads] = [];
      this[kByobRequest] = null;
    }
    get desiredSize() {
      const s = this[R.stream];
      if (s[R.state] === 'errored') return null;
      if (s[R.state] === 'closed') return 0;
      return s[R.hwm] - this[kByteQueueSize];
    }
    get byobRequest() { return this[kByobRequest]; }
    enqueue(chunk) {
      const s = this[R.stream];
      if (s[R.state] !== 'readable') throw new TypeError('Cannot enqueue: stream is not readable');
      if (!ArrayBuffer.isView(chunk)) throw new TypeError('byte stream chunk must be an ArrayBufferView');
      const bytes = viewBytes(chunk).slice();
      if (s[R.readRequests].length > 0) {
        s[R.readRequests].shift().resolve({ value: bytes, done: false });
      } else if (this[kByobReads].length > 0) {
        this._fillByob(bytes);
      } else {
        this[kByteQueue].push(bytes);
        this[kByteQueueSize] += bytes.byteLength;
      }
      pullByte(s);
    }
    close() {
      const s = this[R.stream];
      if (s[R.state] !== 'readable') return;
      s[R.closeRequested] = true;
      if (this[kByteQueueSize] === 0) {
        for (const req of this[kByobReads].splice(0)) req.resolve({ value: sameView(req.view, 0), done: true });
        closeStream(s);
      }
    }
    error(e) { errorStream(this[R.stream], e); }

    _fillByob(bytes) {
      const req = this[kByobReads].shift();
      this[kByobRequest] = null;
      const n = Math.min(req.view.byteLength, bytes.byteLength);
      viewBytes(req.view).set(bytes.subarray(0, n));
      if (bytes.byteLength > n) {
        this[kByteQueue].unshift(bytes.subarray(n));
        this[kByteQueueSize] += bytes.byteLength - n;
      }
      req.resolve({ value: sameView(req.view, n), done: false });
    }
    _respond(bytesWritten) {
      const req = this[kByobReads].shift();
      this[kByobRequest] = null;
      if (req) req.resolve({ value: sameView(req.view, Number(bytesWritten)), done: false });
    }
    _respondWithView(view) {
      const req = this[kByobReads].shift();
      this[kByobRequest] = null;
      if (req) req.resolve({ value: view, done: false });
    }
    _defaultRead() {
      const s = this[R.stream];
      if (this[kByteQueueSize] > 0) {
        const chunk = this[kByteQueue].shift();
        this[kByteQueueSize] -= chunk.byteLength;
        if (s[R.closeRequested] && this[kByteQueueSize] === 0) closeStream(s);
        else pullByte(s);
        return Promise.resolve({ value: chunk, done: false });
      }
      if (s[R.state] === 'closed') return Promise.resolve({ value: undefined, done: true });
      if (s[R.state] === 'errored') return Promise.reject(s[R.storedError]);
      const req = deferred();
      s[R.readRequests].push(req);
      pullByte(s);
      return req.promise;
    }
    _byobRead(view) {
      const s = this[R.stream];
      if (this[kByteQueueSize] > 0) {
        const chunk = this[kByteQueue].shift();
        this[kByteQueueSize] -= chunk.byteLength;
        const n = Math.min(view.byteLength, chunk.byteLength);
        viewBytes(view).set(chunk.subarray(0, n));
        if (chunk.byteLength > n) {
          this[kByteQueue].unshift(chunk.subarray(n));
          this[kByteQueueSize] += chunk.byteLength - n;
        }
        if (s[R.closeRequested] && this[kByteQueueSize] === 0) closeStream(s);
        return Promise.resolve({ value: sameView(view, n), done: false });
      }
      if (s[R.state] === 'closed') return Promise.resolve({ value: sameView(view, 0), done: true });
      if (s[R.state] === 'errored') return Promise.reject(s[R.storedError]);
      const req = deferred();
      req.view = view;
      this[kByobReads].push(req);
      this[kByobRequest] = new ReadableStreamBYOBRequest(this, view);
      pullByte(s);
      return req.promise;
    }
  }
  Object.defineProperty(ReadableByteStreamController.prototype, Symbol.toStringTag,
    { value: 'ReadableByteStreamController', configurable: true });

  class ReadableStreamBYOBReader {
    constructor(stream) {
      if (!(stream instanceof ReadableStream)) throw new TypeError('Not a ReadableStream');
      if (!(stream[R.controller] instanceof ReadableByteStreamController)) {
        throw new TypeError('Cannot get a BYOB reader for a non-byte stream');
      }
      if (stream[R.reader]) throw new TypeError('ReadableStream is already locked');
      this[R.stream] = stream;
      stream[R.reader] = this;
      this._closedDeferred = deferred();
      if (stream[R.state] === 'closed') this._closedDeferred.resolve(undefined);
      else if (stream[R.state] === 'errored') rejectReaderClosed(this, stream[R.storedError]);
    }
    get closed() { return this._closedDeferred ? this._closedDeferred.promise : Promise.reject(new TypeError('released')); }
    read(view) {
      const s = this[R.stream];
      if (!s) return Promise.reject(new TypeError('Reader released'));
      if (!ArrayBuffer.isView(view)) return Promise.reject(new TypeError('read requires an ArrayBufferView'));
      if (view.byteLength === 0) return Promise.reject(new TypeError('read view length is zero'));
      return s[R.controller]._byobRead(view);
    }
    cancel(reason) {
      const s = this[R.stream];
      if (!s) return Promise.reject(new TypeError('Reader released'));
      return cancelStream(s, reason);
    }
    releaseLock() {
      const s = this[R.stream];
      if (!s) return;
      if (s[R.controller][kByobReads].length > 0) throw new TypeError('Cannot release a reader with pending reads');
      s[R.reader] = null;
      this[R.stream] = null;
      this._closedDeferred = null;
    }
  }
  Object.defineProperty(ReadableStreamBYOBReader.prototype, Symbol.toStringTag,
    { value: 'ReadableStreamBYOBReader', configurable: true });

  class ReadableStream {
    constructor(underlyingSource = {}, strategy = {}) {
      const source = underlyingSource || {};
      this[R.source] = source;
      this[R.state] = 'readable';
      this[R.queue] = [];
      this[R.queueSize] = 0;
      this[R.readRequests] = [];
      this[R.closeRequested] = false;
      this[R.pullPromise] = null;
      this[R.reader] = null;
      this[R.storedError] = undefined;
      this[R.strategy] = strategy || {};
      const highWaterMark = strategy == null ? undefined : strategy.highWaterMark;
      const isBytes = source.type === 'bytes';
      this[R.hwm] = highWaterMark === undefined ? (isBytes ? 0 : 1) : Number(highWaterMark);
      this[R.started] = false;
      this[R.controller] = isBytes
        ? new ReadableByteStreamController(this)
        : new ReadableStreamDefaultController(this);
      const pump = isBytes ? pullByte : pullIfNeeded;
      const startResult = typeof source.start === 'function'
        ? Promise.resolve().then(() => source.start(this[R.controller]))
        : Promise.resolve();
      startResult.then(
        () => { this[R.started] = true; pump(this); },
        (err) => errorStream(this, err));
    }
    get locked() { return this[R.reader] !== null; }
    getReader(options) {
      if (options && options.mode === 'byob') return new ReadableStreamBYOBReader(this);
      return new ReadableStreamDefaultReader(this);
    }
    cancel(reason) {
      if (this.locked) return Promise.reject(new TypeError('Cannot cancel a locked stream'));
      return cancelStream(this, reason);
    }
    [Symbol.asyncIterator](options) {
      const reader = this.getReader();
      const preventCancel = !!(options && options.preventCancel);
      return {
        next() {
          return reader.read().then((r) => {
            if (r.done) reader.releaseLock();
            return r;
          });
        },
        return(value) {
          if (!preventCancel) reader.cancel(value);
          reader.releaseLock();
          return Promise.resolve({ value, done: true });
        },
        [Symbol.asyncIterator]() { return this; },
      };
    }
    values(options) { return this[Symbol.asyncIterator](options); }
    tee() {
      const reader = this.getReader();
      let closed = false;
      const make = () => new ReadableStream({
        pull(controller) {
          return reader.read().then((r) => {
            if (r.done) { if (!closed) { closed = true; } controller.close(); return; }
            controller.enqueue(r.value);
          });
        },
        cancel(reason) { return reader.cancel(reason); },
      });
      return [make(), make()];
    }
    pipeTo(dest, options) {
      const reader = this.getReader();
      const writer = dest.getWriter();
      const preventCancel = !!(options && options.preventCancel);
      const preventClose = !!(options && options.preventClose);
      return new Promise((resolve, reject) => {
        const pump = () => reader.read().then((r) => {
          if (r.done) {
            reader.releaseLock();
            const fin = preventClose ? Promise.resolve() : writer.close();
            return fin.then(() => { writer.releaseLock(); resolve(undefined); });
          }
          return writer.write(r.value).then(pump);
        });
        pump().catch((err) => {
          reader.releaseLock();
          if (!preventCancel) reader.cancel(err);
          writer.abort(err);
          reject(err);
        });
      });
    }
    pipeThrough(transform, options) {
      this.pipeTo(transform.writable, options).catch(() => {});
      return transform.readable;
    }
  }
  Object.defineProperty(ReadableStream.prototype, Symbol.toStringTag,
    { value: 'ReadableStream', configurable: true });
  def('ReadableStream', ReadableStream);
  def('ReadableStreamDefaultReader', ReadableStreamDefaultReader);
  def('ReadableStreamDefaultController', ReadableStreamDefaultController);
  def('ReadableByteStreamController', ReadableByteStreamController);
  def('ReadableStreamBYOBReader', ReadableStreamBYOBReader);
  def('ReadableStreamBYOBRequest', ReadableStreamBYOBRequest);

  // ---- WritableStream ----
  const W = {
    state: Symbol('wstate'),
    sink: Symbol('sink'),
    controller: Symbol('wcontroller'),
    writer: Symbol('writer'),
    storedError: Symbol('werror'),
    queue: Symbol('wqueue'),
    inflight: Symbol('inflight'),
    started: Symbol('wstarted'),
    closeDeferred: Symbol('closeDeferred'),
  };

  class WritableStreamDefaultController {
    constructor(stream) { this[W.state] = stream; }
    error(e) { errorWritable(this[W.state], e); }
    get signal() { return undefined; }
  }

  function errorWritable(s, e) {
    if (s[W.state] === 'errored' || s[W.state] === 'closed') return;
    s[W.state] = 'errored';
    s[W.storedError] = e;
    for (const item of s[W.queue].splice(0)) item.reject(e);
    if (s[W.closeDeferred]) s[W.closeDeferred].reject(e);
  }

  function processWrites(s) {
    if (s[W.inflight] || !s[W.started]) return;
    if (s[W.queue].length === 0) return;
    const item = s[W.queue].shift();
    s[W.inflight] = true;
    let result;
    try {
      result = typeof s[W.sink].write === 'function'
        ? s[W.sink].write(item.chunk, s[W.controller]) : undefined;
    } catch (err) { s[W.inflight] = false; errorWritable(s, err); item.reject(err); return; }
    Promise.resolve(result).then(
      () => { s[W.inflight] = false; item.resolve(undefined); processWrites(s); },
      (err) => { s[W.inflight] = false; errorWritable(s, err); item.reject(err); });
  }

  class WritableStreamDefaultWriter {
    constructor(stream) {
      if (stream[W.writer]) throw new TypeError('WritableStream is already locked');
      this[W.state] = stream;
      stream[W.writer] = this;
      this._closedDeferred = deferred();
      this._readyDeferred = deferred();
      this._readyDeferred.resolve(undefined);
      if (stream[W.state] === 'errored') {
        this._closedDeferred.reject(stream[W.storedError]);
      }
    }
    get closed() { return this._closedDeferred.promise; }
    get ready() { return this._readyDeferred.promise; }
    get desiredSize() {
      const s = this[W.state];
      return s[W.state] === 'errored' ? null : (s[W.state] === 'closed' ? 0 : 1);
    }
    write(chunk) {
      const s = this[W.state];
      if (!s) return Promise.reject(new TypeError('Writer released'));
      if (s[W.state] === 'errored') return Promise.reject(s[W.storedError]);
      if (s[W.state] !== 'writable') return Promise.reject(new TypeError('Stream is not writable'));
      const item = deferred();
      item.chunk = chunk;
      s[W.queue].push(item);
      processWrites(s);
      return item.promise;
    }
    close() {
      const s = this[W.state];
      if (!s) return Promise.reject(new TypeError('Writer released'));
      return closeWritable(s);
    }
    abort(reason) {
      const s = this[W.state];
      if (!s) return Promise.reject(new TypeError('Writer released'));
      return abortWritable(s, reason);
    }
    releaseLock() {
      const s = this[W.state];
      if (!s) return;
      s[W.writer] = null;
      this[W.state] = null;
    }
  }

  function closeWritable(s) {
    if (s[W.state] === 'closed') return Promise.resolve(undefined);
    if (s[W.state] === 'errored') return Promise.reject(s[W.storedError]);
    s[W.closeDeferred] = s[W.closeDeferred] || deferred();
    const finish = () => {
      let result;
      try { result = typeof s[W.sink].close === 'function' ? s[W.sink].close() : undefined; }
      catch (err) { errorWritable(s, err); return; }
      Promise.resolve(result).then(
        () => { s[W.state] = 'closed'; s[W.closeDeferred].resolve(undefined);
          if (s[W.writer]) s[W.writer]._closedDeferred.resolve(undefined); },
        (err) => errorWritable(s, err));
    };
    const waitQueue = () => {
      if (s[W.queue].length === 0 && !s[W.inflight]) finish();
      else queueMicrotask(waitQueue);
    };
    waitQueue();
    return s[W.closeDeferred].promise;
  }

  function abortWritable(s, reason) {
    if (s[W.state] === 'closed' || s[W.state] === 'errored') return Promise.resolve(undefined);
    let result;
    try { result = typeof s[W.sink].abort === 'function' ? s[W.sink].abort(reason) : undefined; }
    catch (err) { errorWritable(s, err); return Promise.reject(err); }
    errorWritable(s, reason);
    return Promise.resolve(result).then(() => undefined);
  }

  class WritableStream {
    constructor(underlyingSink = {}, strategy = {}) {
      void strategy;
      const sink = underlyingSink || {};
      this[W.sink] = sink;
      this[W.state] = 'writable';
      this[W.queue] = [];
      this[W.inflight] = false;
      this[W.writer] = null;
      this[W.storedError] = undefined;
      this[W.closeDeferred] = null;
      this[W.started] = false;
      this[W.controller] = new WritableStreamDefaultController(this);
      const startResult = typeof sink.start === 'function'
        ? Promise.resolve().then(() => sink.start(this[W.controller]))
        : Promise.resolve();
      startResult.then(
        () => { this[W.started] = true; processWrites(this); },
        (err) => errorWritable(this, err));
    }
    get locked() { return this[W.writer] !== null; }
    getWriter() { return new WritableStreamDefaultWriter(this); }
    close() {
      if (this.locked) return Promise.reject(new TypeError('Cannot close a locked stream'));
      return closeWritable(this);
    }
    abort(reason) {
      if (this.locked) return Promise.reject(new TypeError('Cannot abort a locked stream'));
      return abortWritable(this, reason);
    }
  }
  Object.defineProperty(WritableStream.prototype, Symbol.toStringTag,
    { value: 'WritableStream', configurable: true });
  def('WritableStream', WritableStream);
  def('WritableStreamDefaultWriter', WritableStreamDefaultWriter);
  def('WritableStreamDefaultController', WritableStreamDefaultController);

  // ---- TransformStream ----
  // The controller is the spec-shaped interface (§TransformStreamDefaultController)
  // the transformer's start/transform/flush receive; it forwards to the
  // readable side's controller. No public constructor.
  const TC = Symbol('readableController');
  class TransformStreamDefaultController {
    constructor() { throw new TypeError('Illegal constructor'); }
    get desiredSize() { return this[TC].desiredSize; }
    enqueue(chunk) { this[TC].enqueue(chunk); }
    error(reason) { this[TC].error(reason); }
    terminate() { try { this[TC].close(); } catch (_) { /* already closed */ } }
  }
  Object.defineProperty(TransformStreamDefaultController.prototype, Symbol.toStringTag,
    { value: 'TransformStreamDefaultController', configurable: true });

  class TransformStream {
    constructor(transformer = {}, writableStrategy = {}, readableStrategy = {}) {
      const t = transformer || {};
      const controller = Object.create(TransformStreamDefaultController.prototype);
      this.readable = new ReadableStream({
        start(readableController) { controller[TC] = readableController; },
        cancel() {},
      }, readableStrategy);
      this.writable = new WritableStream({
        start() {
          if (typeof t.start === 'function') return t.start(controller);
        },
        write(chunk) {
          if (typeof t.transform === 'function') return t.transform(chunk, controller);
          controller.enqueue(chunk);
        },
        close() {
          const flush = typeof t.flush === 'function'
            ? Promise.resolve(t.flush(controller)) : Promise.resolve();
          return flush.then(() => controller.terminate());
        },
        abort(reason) { controller.error(reason); },
      }, writableStrategy);
    }
  }
  Object.defineProperty(TransformStream.prototype, Symbol.toStringTag,
    { value: 'TransformStream', configurable: true });
  def('TransformStream', TransformStream);
  def('TransformStreamDefaultController', TransformStreamDefaultController);

  // ---- TextEncoderStream / TextDecoderStream ----
  class TextEncoderStream extends TransformStream {
    constructor() {
      const encoder = new TextEncoder();
      super({
        transform(chunk, controller) { controller.enqueue(encoder.encode(String(chunk))); },
      });
      Object.defineProperty(this, 'encoding', { value: 'utf-8', enumerable: true });
    }
  }
  Object.defineProperty(TextEncoderStream.prototype, Symbol.toStringTag,
    { value: 'TextEncoderStream', configurable: true });
  def('TextEncoderStream', TextEncoderStream);

  class TextDecoderStream extends TransformStream {
    constructor(label = 'utf-8', options = {}) {
      const decoder = new TextDecoder(label, options);
      super({
        transform(chunk, controller) {
          const text = decoder.decode(chunk);
          if (text) controller.enqueue(text);
        },
        flush(controller) {
          const text = decoder.decode();
          if (text) controller.enqueue(text);
        },
      });
      Object.defineProperty(this, 'encoding', { value: decoder.encoding, enumerable: true });
    }
  }
  Object.defineProperty(TextDecoderStream.prototype, Symbol.toStringTag,
    { value: 'TextDecoderStream', configurable: true });
  def('TextDecoderStream', TextDecoderStream);

  // ---- CompressionStream / DecompressionStream (native deflate/gzip codec) ----
  const nativeCodec = global.__otterStreamCodec;
  delete global.__otterStreamCodec;

  function concatChunks(chunks) {
    let total = 0;
    for (const c of chunks) total += c.length;
    const out = new Uint8Array(total);
    let offset = 0;
    for (const c of chunks) { out.set(c, offset); offset += c.length; }
    return out;
  }

  function toBytes(chunk) {
    if (chunk instanceof Uint8Array) return chunk;
    if (ArrayBuffer.isView(chunk)) return new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength);
    if (chunk instanceof ArrayBuffer) return new Uint8Array(chunk);
    throw new TypeError('Chunk must be a BufferSource');
  }

  const FORMATS = new Set(['gzip', 'deflate', 'deflate-raw']);

  function makeCodecStream(format, decompress) {
    if (!FORMATS.has(format)) {
      throw new TypeError(`Unsupported compression format: '${format}'`);
    }
    if (typeof nativeCodec !== 'function') {
      throw new TypeError('Compression codec is unavailable');
    }
    const chunks = [];
    return new TransformStream({
      transform(chunk) { chunks.push(toBytes(chunk)); },
      flush(controller) {
        const input = concatChunks(chunks);
        controller.enqueue(nativeCodec(format, input, decompress));
      },
    });
  }

  class CompressionStream {
    constructor(format) {
      const ts = makeCodecStream(String(format), false);
      this.readable = ts.readable;
      this.writable = ts.writable;
    }
  }
  Object.defineProperty(CompressionStream.prototype, Symbol.toStringTag,
    { value: 'CompressionStream', configurable: true });
  def('CompressionStream', CompressionStream);

  class DecompressionStream {
    constructor(format) {
      const ts = makeCodecStream(String(format), true);
      this.readable = ts.readable;
      this.writable = ts.writable;
    }
  }
  Object.defineProperty(DecompressionStream.prototype, Symbol.toStringTag,
    { value: 'DecompressionStream', configurable: true });
  def('DecompressionStream', DecompressionStream);

  // ---- Queuing strategies ----
  // Spec: both constructors take a QueuingStrategyInit dictionary whose
  // `highWaterMark` member is required and converted to unrestricted double
  // (NaN and negatives are stored as-is; validation happens at stream
  // construction). The `size` getter returns a per-realm shared function.
  const Q = { hwm: Symbol('highWaterMark') };

  function initHighWaterMark(name, init) {
    if (init === null || (typeof init !== 'object' && typeof init !== 'function')) {
      throw new TypeError(`Failed to construct '${name}': parameter 1 is not an object`);
    }
    const hwm = init.highWaterMark;
    if (hwm === undefined) {
      throw new TypeError(`Failed to construct '${name}': required member highWaterMark is undefined`);
    }
    return Number(hwm);
  }

  const byteLengthSize = function size(chunk) { return chunk.byteLength; };
  const countSize = function size() { return 1; };

  class ByteLengthQueuingStrategy {
    constructor(init) { this[Q.hwm] = initHighWaterMark('ByteLengthQueuingStrategy', init); }
    get highWaterMark() { return this[Q.hwm]; }
    get size() { return byteLengthSize; }
  }
  Object.defineProperty(ByteLengthQueuingStrategy.prototype, Symbol.toStringTag,
    { value: 'ByteLengthQueuingStrategy', configurable: true });
  def('ByteLengthQueuingStrategy', ByteLengthQueuingStrategy);

  class CountQueuingStrategy {
    constructor(init) { this[Q.hwm] = initHighWaterMark('CountQueuingStrategy', init); }
    get highWaterMark() { return this[Q.hwm]; }
    get size() { return countSize; }
  }
  Object.defineProperty(CountQueuingStrategy.prototype, Symbol.toStringTag,
    { value: 'CountQueuingStrategy', configurable: true });
  def('CountQueuingStrategy', CountQueuingStrategy);
})(globalThis);
