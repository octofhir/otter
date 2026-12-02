const { run } = require("./server-core.cjs");
const { build } = require("./application.cjs");
const [, , framework, proto, upstreamPort] = process.argv;
run({
  build, framework, upstreamPort, flightJson: require("./flight-data.cjs"),
  h2: proto === "h2" && require("node:http2"),
  load(name) {
    const exports = require(name);
    return { default: exports, ...exports };
  }
});
