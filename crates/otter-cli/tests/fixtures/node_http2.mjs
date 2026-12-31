import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createRequire } from 'node:module';
import http2, { connect, createServer } from 'node:http2';

const require = createRequire(import.meta.url);
assert.equal(require('http2').createServer, createServer);
assert.equal(http2.connect, connect);

const payload = 'x'.repeat(192 * 1024);
const ids = new Set();
const server = createServer((request, response) => {
  assert.equal(request.httpVersion, '2.0');
  if (request.url === '/snapshot') {
    const fields = { ':status': 202, 'x-original': 'yes' };
    request.stream.respond(fields);
    fields[':status'] = 204;
    fields['x-original'] = 'changed';
    assert.equal(request.stream.sentHeaders[':status'], 202);
    assert.equal(request.stream.sentHeaders['x-original'], 'yes');
    request.stream.end('snapshot');
    return;
  }
  if (request.method === 'GET') {
    const raw = request.rawHeaders;
    raw[raw.indexOf(':method') + 1] = 'POST';
    assert.equal(request.headers[':method'], 'GET');
    response.end('direct response');
    return;
  }
  assert.equal(request.method, 'POST');
  ids.add(request.stream.id);
  let bytes = 0;
  request.on('data', (chunk) => { bytes += chunk.length; });
  request.on('end', () => {
    assert.equal(bytes, payload.length);
    response.setHeader('x-test', request.url);
    response.setHeader('set-cookie', ['one=1', 'two=2']);
    response.writeHead(201);
    response.end(payload);
  });
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
const client = connect(`http://127.0.0.1:${server.address().port}`);
await once(client, 'connect');

await Promise.all([1, 2, 3].map((number) => new Promise((resolve, reject) => {
  const path = '/stream/' + number;
  const stream = client.request({ ':method': 'POST', ':path': path });
  let received = 0;
  stream.on('response', (headers) => {
    assert.equal(headers[':status'], 201);
    assert.equal(headers['x-test'], path);
    assert.deepEqual(headers['set-cookie'], ['one=1', 'two=2']);
  });
  stream.on('data', (chunk) => {
    assert.equal(chunk[0], 120);
    received += chunk.length;
  });
  stream.on('error', reject);
  stream.on('end', () => {
    assert.equal(received, payload.length);
    assert.equal(stream.id % 2, 1);
    resolve();
  });
  stream.end(payload);
})));
assert.deepEqual([...ids].sort(), [1, 3, 5]);
const direct = client.request({ ':path': '/direct' });
let small = '';
direct.on('data', (chunk) => { small += chunk.toString(); });
await once(direct, 'end');
assert.equal(small, 'direct response');

const snapshot = client.request({ ':path': '/snapshot' });
const snapshotHeaders = once(snapshot, 'response');
snapshot.resume();
const snapshotEnd = once(snapshot, 'end');
const [sent] = await snapshotHeaders;
assert.equal(sent[':status'], 202);
assert.equal(sent['x-original'], 'yes');
await snapshotEnd;

const clientClosed = once(client, 'close');
client.close();
await clientClosed;
const serverClosed = once(server, 'close');
server.close();
await serverClosed;
console.log('HTTP/2 streams verified');
