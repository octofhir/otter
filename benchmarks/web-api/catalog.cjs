// Each request serializes one page of the installed TypeScript message catalog.
const messages = require("./catalog-data.json");
const framework = process.argv[2];
const host = "127.0.0.1";
const pages = [];
for (let start = 0; start < messages.length; start += 64) {
  pages.push({ offset: start, total: messages.length, records: messages.slice(start, start + 64) });
}

function ready(server) {
  console.log("READY " + server.address().port + " " + process.pid);
}

async function listen() {
  if (framework === "fastify") {
    const server = require("fastify")({ logger: false });
    server.get("/messages/:page", (request, reply) => reply.send(pages[Number(request.params.page)]));
    await server.listen({ port: 0, host });
    ready(server.server);
  } else if (framework === "hono") {
    const { Hono } = require("hono");
    const { serve } = require("@hono/node-server");
    const app = new Hono();
    app.get("/messages/:page", c => c.json(pages[Number(c.req.param("page"))]));
    const server = serve({ fetch: app.fetch, hostname: host, port: 0 }, () => ready(server));
  } else {
    throw Error("Unknown framework " + framework);
  }
}

listen().catch(error => { console.error(error); process.exitCode = 1; });
