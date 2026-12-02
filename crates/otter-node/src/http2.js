'use strict';

// The host binding owns wire framing, HPACK, and flow control. This shim owns
// Node's stream callbacks and the request/response compatibility surface.
const { EventEmitter } = require('node:events');
const { Duplex, Readable, Writable } = require('node:stream');
const { Buffer } = require('node:buffer');
const { utcDate } = require('internal/http');
const native = require('internal/otter/http2');

const servers = new Map();
const sessions = new Map();
const streams = new Map();

const constants = Object.freeze({
  NGHTTP2_NO_ERROR: 0,
  NGHTTP2_PROTOCOL_ERROR: 1,
  NGHTTP2_INTERNAL_ERROR: 2,
  NGHTTP2_FLOW_CONTROL_ERROR: 3,
  NGHTTP2_STREAM_CLOSED: 5,
  NGHTTP2_REFUSED_STREAM: 7,
  NGHTTP2_CANCEL: 8,
  NGHTTP2_COMPRESSION_ERROR: 9,
  HTTP2_HEADER_STATUS: ':status',
  HTTP2_HEADER_METHOD: ':method',
  HTTP2_HEADER_PATH: ':path',
  HTTP2_HEADER_SCHEME: ':scheme',
  HTTP2_HEADER_AUTHORITY: ':authority',
  HTTP2_HEADER_CONTENT_TYPE: 'content-type',
  HTTP2_HEADER_CONTENT_LENGTH: 'content-length',
  HTTP2_HEADER_COOKIE: 'cookie',
  HTTP2_HEADER_SET_COOKIE: 'set-cookie',
  HTTP2_METHOD_GET: 'GET',
  HTTP2_METHOD_HEAD: 'HEAD',
  HTTP2_METHOD_POST: 'POST',
  HTTP2_STATUS_OK: 200,
});

function error(code, text) {
  const result = new Error(text);
  result.code = code;
  return result;
}

function pairs(headers) {
  const result = [];
  for (const name of Object.keys(headers)) {
    const key = name.toLowerCase();
    const value = headers[name];
    if (value === undefined) continue;
    if (Array.isArray(value)) {
      for (const item of value) result.push(key, String(item));
    } else result.push(key, String(value));
  }
  return result;
}

function unpack(pairs) {
  const headers = Object.create(null);
  for (let i = 0; i < pairs.length; i += 2) {
    const key = pairs[i];
    const value = key === ':status' ? Number(pairs[i + 1]) : pairs[i + 1];
    if (key === 'set-cookie') (headers[key] ??= []).push(value);
    else if (headers[key] === undefined) headers[key] = value;
    else headers[key] += (key === 'cookie' ? '; ' : ', ') + value;
  }
  return headers;
}

function setTimeoutOn(owner, ms, callback) {
  clearTimeout(owner._timeout);
  if (callback !== undefined) owner.once('timeout', callback);
  owner._timeout = ms > 0 ? setTimeout(() => owner.emit('timeout'), ms).unref() : undefined;
  return owner;
}

class Http2Stream extends Duplex {
  constructor(handle, session, reply, endSent = false, id = undefined) {
    super({ allowHalfOpen: true, autoDestroy: false });
    this.id = id;
    this._handle = handle;
    this.session = session;
    this.rstCode = 0;
    this.sentHeaders = undefined;
    this._reply = reply;
    this._endSent = endSent;
    this._writeDone = undefined;
    this._nativeClosed = false;
    streams.set(handle, this);
    session._streams.add(this);
  }

  setTimeout(ms, callback) { return setTimeoutOn(this, ms, callback); }

  _read() { native.read(this._handle); }

  _write(chunk, encoding, callback) {
    try {
      if (this._reply && !this.sentHeaders) this.respond();
      native.write(this._handle, typeof chunk === 'string' ? Buffer.from(chunk, encoding) : chunk);
      this._writeDone = callback;
    } catch (err) {
      callback(err);
    }
  }

  _final(callback) {
    try {
      if (this._endSent) return callback();
      if (this._reply && !this.sentHeaders) {
        this.respond(undefined, { endStream: true });
        return callback();
      }
      native.end(this._handle);
      this._endSent = true;
      this._writeDone = callback;
    } catch (err) {
      callback(err);
    }
  }

  close(code = constants.NGHTTP2_NO_ERROR, callback) {
    if (callback !== undefined) this.once('close', callback);
    this.rstCode = code;
    this._reset = true;
    if (!this._nativeClosed) native.reset(this._handle, code);
  }

  _destroy(err, callback) {
    clearTimeout(this._timeout);
    if (!this._nativeClosed) {
      this.rstCode ||= err ? constants.NGHTTP2_INTERNAL_ERROR : constants.NGHTTP2_CANCEL;
      native.reset(this._handle, this.rstCode);
    }
    if (this._writeDone) {
      this._completeWrite(err || error('ERR_HTTP2_INVALID_STREAM', 'HTTP/2 stream closed'));
    }
    callback(err);
  }

  _completeWrite(err) {
    const callback = this._writeDone;
    this._writeDone = undefined;
    if (callback) callback(err);
  }

  _closed() {
    this._nativeClosed = true;
    this.session._streams.delete(this);
    if (!this.destroyed) {
      // Let the Readable and Writable publish end/finish before close.
      if (this.readableEnded || this._inputEnded || this._reset || !this._endSent) this.destroy();
      else this.once('end', () => this.destroy());
    }
    this.session._maybeClose();
  }
}

class ServerHttp2Stream extends Http2Stream {
  constructor(handle, session, id) {
    super(handle, session, true, false, id);
  }

  respond(headers = {}, options = {}) {
    const end = options.endStream === true;
    if (this.sentHeaders) {
      throw error('ERR_HTTP2_HEADERS_SENT', 'Response headers have already been sent');
    }
    this._sendHead({ ':status': 200, ...headers }, end);
    if (this._endSent && !this.writableEnded) this.end();
  }

  _sendHead(outgoing, end, chunk) {
    if (this.sentHeaders) {
      throw error('ERR_HTTP2_HEADERS_SENT', 'Response headers have already been sent');
    }
    native.respond(this._handle, pairs(outgoing), end, chunk);
    this.sentHeaders = outgoing;
    this._endSent = end;
  }
}

class Http2Session extends EventEmitter {
  constructor(id, authority, server, encrypted) {
    super();
    this._id = id;
    this._authority = authority;
    this._streams = new Set();
    this._server = server;
    this._closing = false;
    this.closed = false;
    this.destroyed = false;
    this.connecting = !server;
    this.encrypted = encrypted;
    this.alpnProtocol = encrypted ? 'h2' : 'h2c';
    this.socket = { encrypted, alpnProtocol: this.alpnProtocol };
    sessions.set(id, this);
  }

  close(callback) {
    if (callback !== undefined) this.once('close', callback);
    this.closed = true;
    if (this._server) native.close(this._id);
    else this._maybeClose();
  }

  _maybeClose() {
    if (!this._server && this.closed && !this._closing && this._streams.size === 0) {
      this._closing = true;
      native.close(this._id);
    }
  }

  destroy(err) {
    if (this.destroyed || this._closing) return;
    this.closed = this._closing = true;
    for (const stream of this._streams) stream.destroy(err);
    native.close(this._id);
    if (err) process.nextTick(() => this.emit('error', err));
  }

  ref() { native.hold(this._id, true); return this; }
  unref() { native.hold(this._id, false); return this; }
  setTimeout(ms, callback) { return setTimeoutOn(this, ms, callback); }

  _closed() {
    clearTimeout(this._timeout);
    this.destroyed = this.closed = true;
    this.connecting = false;
    this.emit('close');
  }
}

class ClientHttp2Session extends Http2Session {
  request(headers = {}, options = {}) {
    if (this.closed || this.destroyed) {
      throw error('ERR_HTTP2_INVALID_SESSION', 'The session is closed');
    }
    const method = headers[':method'] ?? 'GET';
    const head = { ':method': method, ':authority': this._authority,
      ':scheme': this.encrypted ? 'https' : 'http', ':path': '/', ...headers };
    const end = options.endStream ?? (method === 'GET' || method === 'HEAD' || method === 'DELETE');
    const id = native.request(this._id, pairs(head), end);
    const stream = new Http2Stream(id, this, false, end);
    if (end) stream.end();
    return stream;
  }
}

class Http2ServerRequest extends Readable {
  constructor(stream, headers, options, rawHeaders, end = false) {
    super(options);
    this.stream = stream;
    this._headers = headers;
    this._rawHeaders = rawHeaders ?? pairs(headers);
    this.httpVersion = '2.0';
    this.httpVersionMajor = 2;
    this.httpVersionMinor = 0;
    this.complete = end;
    if (end) {
      this.push(null);
      return;
    }
    stream.on('data', (chunk) => { if (!this.push(chunk)) stream.pause(); });
    stream.once('end', () => { this.complete = true; this.push(null); });
    stream.on('trailers', (trailers) => { this._trailers = trailers; this._rawTrailers = pairs(trailers); });
    stream.on('error', (err) => this.destroy(err));
    stream.on('close', () => { if (!this.complete) this.destroy(); });
  }

  get socket() { return this.stream.session.socket; }
  get connection() { return this.socket; }
  get headers() { return this._headers ??= unpack(this._rawHeaders); }
  set headers(headers) { this._headers = headers; }
  get rawHeaders() { return this._exposedRawHeaders ??= this._rawHeaders.slice(); }
  get trailers() { return this._trailers ??= Object.create(null); }
  get rawTrailers() { return this._rawTrailers ??= []; }
  get method() { return this._pseudoHeader(':method'); }
  get url() { return this._pseudoHeader(':path'); }
  get authority() { return this._pseudoHeader(':authority'); }
  get scheme() { return this._pseudoHeader(':scheme'); }
  _pseudoHeader(name) {
    if (this._headers !== undefined) return this._headers[name];
    for (let i = 0; i < this._rawHeaders.length; i += 2) {
      const key = this._rawHeaders[i];
      if (key === name) return this._rawHeaders[i + 1];
      if (key[0] !== ':') break;
    }
  }
  _read() { if (!this.complete) this.stream.resume(); }
  _destroy(err, callback) {
    if (!this.complete && !this.stream.destroyed) this.stream.destroy(err);
    callback(err);
  }
  setTimeout(ms, callback) { this.stream.setTimeout(ms, callback); return this; }
}

class Http2ServerResponse extends Writable {
  constructor(stream, options) {
    super(options);
    this.stream = stream;
    this.statusCode = 200;
    this.sendDate = true;
    this._headers = Object.create(null);
    stream.once('error', (err) => this.destroy(err));
    stream.once('close', () => { if (!this.writableFinished) this.destroy(); });
  }

  get socket() { return this.stream.session.socket; }
  get connection() { return this.socket; }
  get headersSent() { return this.stream.sentHeaders !== undefined; }
  setHeader(name, value) {
    if (this.headersSent) throw error('ERR_HTTP2_HEADERS_SENT', 'Response headers have already been sent');
    this._headers[String(name).toLowerCase()] = value;
    return this;
  }
  appendHeader(name, value) {
    const old = this.getHeader(name);
    return this.setHeader(name, old === undefined ? value : [].concat(old, value));
  }
  getHeader(name) { return this._headers[String(name).toLowerCase()]; }
  getHeaderNames() { return Object.keys(this._headers); }
  getHeaders() { return { __proto__: null, ...this._headers }; }
  hasHeader(name) { return Object.hasOwn(this._headers, String(name).toLowerCase()); }
  removeHeader(name) {
    if (this.headersSent) throw error('ERR_HTTP2_HEADERS_SENT', 'Response headers have already been sent');
    delete this._headers[String(name).toLowerCase()];
  }

  writeHead(statusCode, statusMessage, headers) {
    this.statusCode = statusCode;
    const extra = typeof statusMessage === 'string' ? headers : statusMessage;
    for (const [key, value] of Object.entries(extra ?? {})) this.setHeader(key, value);
    this.flushHeaders();
    return this;
  }

  flushHeaders() {
    if (this.headersSent) return;
    this.stream.respond(this._responseHeaders());
  }

  _responseHeaders() {
    if (this.sendDate && !this.hasHeader('date')) this.setHeader('date', utcDate());
    return { ...this._headers, ':status': this.statusCode };
  }

  end(chunk, encoding, callback) {
    // Writable starts a single uncorked terminal chunk synchronously. Its
    // usual write and finish callbacks still own lifecycle and error delivery.
    const combine = (typeof chunk === 'string' || chunk instanceof Uint8Array)
      && !this.headersSent && !this.writableEnded && this.writableLength === 0 && this.writableCorked === 0;
    if (!combine) return super.end(chunk, encoding, callback);
    this._terminalChunk = true;
    try {
      return super.end(chunk, encoding, callback);
    } finally {
      this._terminalChunk = false;
    }
  }

  _write(chunk, encoding, callback) {
    if (this._terminalChunk) {
      try {
        this.stream._sendHead(this._responseHeaders(), true,
          typeof chunk === 'string' ? Buffer.from(chunk, encoding) : chunk);
        this.stream._writeDone = (err) => {
          if (!err && !this.stream.writableEnded) this.stream.end();
          callback(err);
        };
      } catch (err) {
        callback(err);
      }
      return;
    }
    this.flushHeaders();
    this.stream.write(chunk, encoding, callback);
  }
  _final(callback) {
    this.flushHeaders();
    this.stream.end(callback);
  }
  _destroy(err, callback) {
    if (!this.writableFinished && !this.stream.destroyed) this.stream.destroy(err);
    callback(err);
  }
  setTimeout(ms, callback) { this.stream.setTimeout(ms, callback); return this; }
}

class Http2Server extends EventEmitter {
  constructor(options, listener, secure = false) {
    super();
    this._options = options;
    this._secure = secure;
    this.listening = false;
    if (listener) this.on('request', listener);
  }

  listen(port, host, callback) {
    if (this._address) throw error('ERR_SERVER_ALREADY_LISTEN', 'Server is already listening');
    const callbackArg = Array.from(arguments).find((arg) => typeof arg === 'function');
    if (callbackArg) this.once('listening', callbackArg);
    if (port !== null && typeof port === 'object') {
      host = port.host;
      port = port.port;
    }
    if (typeof host !== 'string') host = '::';
    try {
      const cert = this._secure ? pem(this._options.cert) : undefined;
      const key = this._secure ? pem(this._options.key) : undefined;
      this._address = native.listen(host, Number(port ?? 0), cert, key);
    } catch (err) {
      process.nextTick(() => this.emit('error', err));
      return this;
    }
    this.listening = true;
    servers.set(this._address.id, this);
    process.nextTick(() => { if (this.listening) this.emit('listening'); });
    return this;
  }

  address() {
    if (!this.listening) return null;
    const { address, family, port } = this._address;
    return { address, family, port };
  }

  close(callback) {
    if (callback) this.once('close', callback);
    if (this._address) {
      this.listening = false;
      native.close(this._address.id);
    } else {
      process.nextTick(() => this.emit('close'));
    }
    return this;
  }

  ref() { if (this._address) native.hold(this._address.id, true); return this; }
  unref() { if (this._address) native.hold(this._address.id, false); return this; }
  setTimeout(ms, callback) { return setTimeoutOn(this, ms, callback); }

  _request(handle, session, rawHeaders, id, end) {
    const raw = this.listenerCount('stream') > 0;
    const Req = this._options.Http2ServerRequest ?? Http2ServerRequest;
    const headers = raw || Req !== Http2ServerRequest ? unpack(rawHeaders) : undefined;
    const stream = new ServerHttp2Stream(handle, session, id);
    if (raw) this.emit('stream', stream, headers, 0, rawHeaders);
    if (this.listenerCount('request') > 0) {
      const Res = this._options.Http2ServerResponse ?? Http2ServerResponse;
      this.emit('request', new Req(stream, headers, undefined, rawHeaders, end), new Res(stream));
    } else if (!raw) {
      stream.respond({ ':status': 404 }, { endStream: true });
    }
    if (end) {
      stream._inputEnded = true;
      stream.push(null);
    }
  }
}

function createServer(options, listener) {
  if (typeof options === 'function') return new Http2Server({}, options);
  return new Http2Server(options ?? {}, listener);
}

function pem(value) {
  return Array.isArray(value) ? value.map((part) => String(part)).join('\n') : String(value);
}

function checkTlsOptions(options) {
  for (const key of ['minVersion', 'maxVersion', 'secureProtocol', 'secureOptions',
    'ciphers', 'sigalgs', 'ALPNProtocols', 'checkServerIdentity', 'secureContext', 'pfx']) {
    if (options?.[key] !== undefined) {
      throw error('ERR_NOT_IMPLEMENTED', 'Unsupported node:http2 TLS option ' + key);
    }
  }
}

function createSecureServer(options, listener) {
  checkTlsOptions(options);
  if (options?.allowHTTP1 || options?.requestCert) {
    throw error('ERR_NOT_IMPLEMENTED', 'HTTP/1 fallback and client certificates are not supported by node:http2');
  }
  return new Http2Server(options ?? {}, listener, true);
}

function connect(authority, options, listener) {
  if (typeof options === 'function') {
    listener = options;
    options = undefined;
  }
  const address = new URL(authority);
  const secure = address.protocol === 'https:';
  if (!secure && address.protocol !== 'http:') {
    throw error('ERR_INVALID_PROTOCOL', 'HTTP/2 requires an http: or https: URL');
  }
  if (options?.createConnection || (secure && (options?.rejectUnauthorized === false ||
      options?.servername || options?.cert || options?.key))) {
    throw error('ERR_NOT_IMPLEMENTED', 'Custom sockets or TLS peer verification are not supported by node:http2');
  }
  if (secure) checkTlsOptions(options);
  const host = address.hostname.startsWith('[') ? address.hostname.slice(1, -1) : address.hostname;
  const port = address.port === '' ? (secure ? 443 : 80) : Number(address.port);
  const id = native.connect(host, port, secure, options?.ca === undefined ? undefined : pem(options.ca));
  const session = new ClientHttp2Session(id, address.host, undefined, secure);
  if (listener) session.once('connect', listener);
  return session;
}

function getDefaultSettings() {
  return {
    headerTableSize: 4096,
    enablePush: true,
    initialWindowSize: 65535,
    maxFrameSize: 16384,
    maxConcurrentStreams: 4294967295,
    maxHeaderListSize: 65535,
    maxHeaderSize: 65535,
    enableConnectProtocol: false,
  };
}

native.dispatch((kind, id, value, extra) => {
  if (kind === 'session') {
    const server = servers.get(id);
    if (!server) return;
    const session = new Http2Session(value, undefined, server, server._secure);
    server.emit('session', session);
    return;
  }
  if (kind === 'request') {
    const server = servers.get(id);
    const session = sessions.get(extra);
    if (server && session) server._request(value[0], session, value[1], value[2], value[3]);
    return;
  }
  if (kind === 'serverClose') {
    const server = servers.get(id);
    servers.delete(id);
    if (!server) return;
    server._address = undefined;
    clearTimeout(server._timeout);
    server.emit('close');
    return;
  }
  if (kind === 'connect' || kind === 'sessionError' || kind === 'sessionClose') {
    const session = sessions.get(id);
    if (!session) return;
    if (kind === 'connect') {
      session.connecting = false;
      session.emit('connect', session, session.socket);
    } else if (kind === 'sessionError') {
      session.emit('error', error('ERR_HTTP2_SESSION_ERROR', value));
    } else {
      sessions.delete(id);
      session._closed();
    }
    return;
  }
  const stream = streams.get(id);
  if (!stream) return;
  switch (kind) {
    case 'ready': stream.id = value; stream.emit('ready'); break;
    case 'response': stream.emit('response', unpack(value), 0, value); break;
    case 'trailers': stream.emit('trailers', unpack(value), 0, value); break;
    case 'data': stream.push(Buffer.from(value)); break;
    case 'end': stream.push(null); break;
    case 'writeDone': stream._completeWrite(); break;
    case 'streamError': stream.destroy(error('ERR_HTTP2_STREAM_ERROR', value)); break;
    case 'streamClose':
      streams.delete(id);
      stream._closed();
      break;
  }
});

module.exports = {
  connect,
  createServer,
  createSecureServer,
  constants,
  getDefaultSettings,
  Http2ServerRequest,
  Http2ServerResponse,
  sensitiveHeaders: Symbol('nodejs.http2.sensitiveHeaders'),
};
