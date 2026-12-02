export function run({ http, fs, build, load, framework, dataPath, upstreamPort, flightJson, h2 }) {
  const app = build(JSON.parse(flightJson ?? fs.readFileSync(dataPath, "utf8")));
  const hostname = "127.0.0.1";
  const ok = (body) => ({ status: 200, body });

  const routes = [
    { method: "GET", path: "/health", run: () => ok({ ready: true }) },
    { method: "GET", path: "/flights/id/:id", run: ({ id }) => ok(app.lookup(id)) },
    { method: "GET", path: "/flights", run: ({ origin }) => ok(app.search(origin)) },
    { method: "POST", path: "/flights", run: ({ body }) => app.batch(body) },
    {
      method: "GET",
      path: "/dashboard/:id",
      async run({ id }) {
        const upstream = "http://" + hostname + ":" + upstreamPort;
        const [plane, delay] = await Promise.all([
          fetch(upstream + "/route?id=" + id).then((reply) => reply.json()),
          fetch(upstream + "/delay?id=" + id).then((reply) => reply.json()),
        ]);
        return ok({ plane, delay });
      },
    },
  ];

  const failed = (error) => {
    console.error(error?.stack ?? error);
    process.exitCode = 1;
  };
  const ready = (server) => console.log("READY " + server.address().port + " " + process.pid);

  function listen(server) {
    server.on("error", failed);
    server.listen(0, hostname, () => ready(server));
  }

  async function rawBody(request) {
    const chunks = [];
    for await (const chunk of request) chunks.push(chunk);
    return JSON.parse(Buffer.concat(chunks).toString("utf8"));
  }

  async function rawHandler(req, res) {
    const url = new URL(req.url, "http://127.0.0.1");
    for (const route of routes) {
      if (route.method !== req.method) continue;
      const [prefix] = route.path.split(":");
      const parameter = prefix.length < route.path.length;
      if (parameter ? !url.pathname.startsWith(prefix) : url.pathname !== prefix) continue;
      const result = await route.run({
        id: parameter ? url.pathname.slice(prefix.length) : undefined,
        origin: url.searchParams.get("origin"),
        body: req.method === "POST" ? await rawBody(req) : undefined,
      });
      res.writeHead(result.status, { "content-type": "application/json" });
      res.end(JSON.stringify(result.body));
      return;
    }
    res.writeHead(404).end();
  }

  async function listenFramework() {
    switch (framework) {
      case "node-http":
        listen(http.createServer((req, res) => rawHandler(req, res).catch((error) => {
          res.writeHead(500).end();
          failed(error);
        })));
        break;
      case "express": {
        const { default: express } = await load("express");
        const server = express();
        server.disable("etag");
        server.use(express.json());
        for (const route of routes) {
          server[route.method.toLowerCase()](route.path, async (req, res) => {
            const result = await route.run({ id: req.params.id, origin: req.query.origin, body: req.body });
            res.status(result.status).json(result.body);
          });
        }
        listen(http.createServer(server));
        break;
      }
      case "hono": {
        const { Hono } = await load("hono");
        const { serve } = await load("@hono/node-server");
        const server = new Hono();
        for (const route of routes) {
          server.on(route.method, route.path, async (c) => {
            const result = await route.run({
              id: c.req.param("id"),
              origin: c.req.query("origin"),
              body: route.method === "POST" ? await c.req.json() : undefined,
            });
            return c.json(result.body, result.status);
          });
        }
        const listening = serve({ fetch: server.fetch, ...(h2 && { createServer: h2.createServer }), port: 0, hostname }, () => ready(listening));
        listening.on("error", failed);
        break;
      }
      case "fastify": {
        const { default: fastify } = await load("fastify");
        const server = fastify({ logger: false, http2: Boolean(h2) });
        for (const route of routes) {
          server.route({
            method: route.method,
            url: route.path,
            async handler(req, reply) {
              const result = await route.run({ id: req.params.id, origin: req.query.origin, body: req.body });
              return reply.code(result.status).send(result.body);
            },
          });
        }
        await server.listen({ port: 0, host: hostname });
        ready(server.server);
        break;
      }
      default:
        throw Error("Unknown HTTP framework " + framework);
    }
  }

  return listenFramework().catch(failed);
}
