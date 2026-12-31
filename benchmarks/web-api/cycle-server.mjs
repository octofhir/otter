import { run } from "./server-core.mjs";
import { build } from "./application.mjs";
import flightJson from "./flight-data.mjs";
const [, , framework, proto, upstreamPort] = process.argv;
run({
  build, framework, upstreamPort, flightJson,
  h2: proto === "h2" && await import("node:http2"),
  load: name => import(name)
});
