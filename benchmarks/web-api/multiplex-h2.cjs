// Each lane has one outstanding stream on the same established h2c session.
// Preserve each distinct response for the Python driver's independent oracle.
const { readFileSync } = require("node:fs");
const { connect } = require("node:http2");
const { once } = require("node:events");

async function main() {
  const { port, clients, fixtures, jobs, timeoutMs } = JSON.parse(readFileSync(0, "utf8"));
  const session = connect("http://127.0.0.1:" + port);
  const timeout = setTimeout(() => session.destroy(new Error("HTTP/2 wave timeout")), timeoutMs);
  const observations = fixtures.map(() => new Map());
  const latencies = [];
  async function request(index) {
    const { method, path, body } = fixtures[index];
    const headers = { ":method": method, ":path": path };
    if (body !== null) {
      headers["content-type"] = "application/json";
      headers["content-length"] = Buffer.byteLength(body);
    }
    const start = performance.now();
    const stream = session.request(headers, { endStream: body === null });
    const reply = once(stream, "response");
    if (body !== null) stream.end(body);
    const [head] = await reply;
    const chunks = [];
    for await (const chunk of stream) chunks.push(chunk);
    latencies.push(performance.now() - start);
    const text = Buffer.concat(chunks).toString("base64");
    const status = head[":status"];
    const seen = observations[index];
    if (!seen.has(status)) seen.set(status, new Set());
    seen.get(status).add(text);
  }
  try {
    await once(session, "connect");
    const started = performance.now();
    await Promise.all(Array.from({ length: clients }, async (_, lane) => {
      for (let i = lane; i < jobs.length; i += clients) await request(jobs[i]);
    }));
    const elapsedMs = performance.now() - started;
    const responses = [];
    for (const [index, statuses] of observations.entries()) {
      for (const [status, bodies] of statuses) {
        for (const body of bodies) responses.push({ index, status, body });
      }
    }
    console.log(JSON.stringify({ elapsedMs, latencies, responses }));
  } finally {
    clearTimeout(timeout);
    session.destroy();
  }
}

main().catch(error => { console.error(error); process.exitCode = 1; });
