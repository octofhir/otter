const [mode, target] = process.argv.slice(2);
const http2 = require("node:http2");
const assert = mode === "client" ? require("node:assert/strict") : undefined;
const concurrency = 8;
const warmup = 150;
const count = 2400;
const host = "127.0.0.1";

function ready(server) {
  console.log("READY " + server.address().port + " " + process.pid);
}

function serve(framework) {
  if (framework === "hono") {
    const { Hono } = require("hono");
    const { serve } = require("@hono/node-server");
    const app = new Hono();
    app.get("/query/:id", (c) => c.json({ path: new URL(c.req.url).pathname, ok: true }));
    const server = serve({
      fetch: app.fetch, createServer: http2.createServer, hostname: host, port: 0,
    }, () => ready(server));
    return;
  }
  if (framework === "fastify") {
    const server = require("fastify")({ http2: true, logger: false });
    server.get("/query/:id", (request) => ({ path: request.url, ok: true }));
    server.listen({ port: 0, host }).then(() => ready(server.server), (error) => {
      console.error(error);
      process.exitCode = 1;
    });
    return;
  }
  const server = http2.createServer((request, response) => {
    response.setHeader("content-type", "application/json");
    response.end(JSON.stringify({ path: request.url, ok: true }));
  });
  server.listen(0, host, () => ready(server));
}

function request(session, index) {
  return new Promise((resolve, reject) => {
    const path = "/query/" + index;
    const started = performance.now();
    const stream = session.request({ ":path": path });
    let status;
    let body = "";
    stream.on("response", (headers) => { status = headers[":status"]; });
    stream.on("data", (chunk) => { body += chunk.toString(); });
    stream.once("error", reject);
    stream.once("end", () => {
      const elapsed = performance.now() - started;
      try {
        assert.equal(status, 200);
        assert.deepEqual(JSON.parse(body), { path, ok: true });
        resolve(elapsed);
      } catch (error) {
        reject(error);
      }
    });
  });
}

async function wave(session, length, offset) {
  const samples = [];
  const started = performance.now();
  await Promise.all(Array.from({ length: concurrency }, (_, lane) => (async () => {
    for (let i = lane; i < length; i += concurrency) {
      samples.push(await request(session, offset + i));
    }
  })()));
  const elapsed = performance.now() - started;
  samples.sort((a, b) => a - b);
  return { rps: length * 1000 / elapsed, p95Ms: samples[Math.ceil(length * 0.95) - 1] };
}

function measure(address) {
  const session = http2.connect(address);
  let failure;
  session.once("error", (error) => { failure = error; });
  session.once("connect", async () => {
    try {
      await wave(session, warmup, 0);
      console.log(JSON.stringify({ ...await wave(session, count, warmup), requests: warmup + count }));
    } catch (error) {
      failure = error;
    } finally {
      session.close();
    }
  });
  session.once("close", () => {
    if (failure) {
      console.error(failure);
      process.exitCode = 1;
    }
  });
}

if (mode === "server") serve(target);
else if (mode === "client") measure(target);
else throw Error("Expected server or client");
