---
title: HTTP/2 in Node.js applications
---

Import `node:http2` to serve and request HTTP/2 streams. `createServer()`
uses direct cleartext HTTP/2. `createSecureServer({ cert, key })` uses PEM
credentials and negotiates `h2` over TLS. Clients use `connect()` with an
`http:` or `https:` URL. TLS clients verify the certificate and server name,
and accept a custom PEM trust store through the `ca` option.

```js
import { createServer } from 'node:http2';

const server = createServer((req, res) => {
  res.setHeader('content-type', 'application/json');
  res.end(JSON.stringify({ path: req.url, httpVersion: req.httpVersion }));
});

server.listen(8080, '127.0.0.1');
```

Run the example with `otter --allow-net=127.0.0.1 run server.mjs`. A program
without a network grant can import the module, and listen and dial calls
require a grant for their host.

The module supports multiplexed requests, request and response data streams,
response headers, flow control, resets, and closing sessions. It exposes the
request/response compatibility classes and the low-level `stream` event.
HTTP/1 fallback over ALPN, custom TLS sockets and mutual TLS, server push,
outgoing trailers, and SETTINGS updates are outside the current surface.
