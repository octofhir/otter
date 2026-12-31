import net from 'node:net';
import { Buffer } from 'node:buffer';
import assert from 'node:assert/strict';

const callbacks = [];
const server = net.createServer(socket => {
  const chunks = [];
  socket.pause();
  setTimeout(() => socket.resume(), 25);
  socket.on('data', chunk => chunks.push(chunk));
  socket.on('end', () => {
    const bytes = Buffer.concat(chunks);
    assert.equal(bytes.length, expected.length);
    assert.equal(Buffer.compare(bytes, expected), 0);
  });
});
const large = 'café𐀀'.repeat(160000);
const pieces = [
  [large, 'utf8'], ['', 'latin1'], [Buffer.alloc(0)], ['\uD800', 'utf8'],
  ['\uDC00', 'utf8'], ['éb', 'latin1'], [Buffer.from([0, 255])], ['fin', 'utf16le'],
];
const expected = Buffer.concat(pieces.map(([value, encoding]) =>
  typeof value === 'string' ? Buffer.from(value, encoding) : value));
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
await new Promise((resolve, reject) => {
  const socket = net.connect(server.address().port, '127.0.0.1', () => {
    socket.cork();
    for (let i = 0; i < 3; i++) socket.write(...pieces[i], () => callbacks.push(i));
    socket.uncork();
    socket.cork();
    for (let i = 3; i < pieces.length; i++) socket.write(...pieces[i], () => callbacks.push(i));
    socket.uncork();
    socket.end();
  });
  socket.once('error', reject);
  socket.once('close', resolve);
});
await new Promise(resolve => server.close(resolve));
assert.deepEqual(callbacks, pieces.map((_, i) => i));
